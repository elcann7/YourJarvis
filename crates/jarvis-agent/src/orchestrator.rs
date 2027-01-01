use crate::acp::AcpClient;
use crate::api_pool::ApiTier;
use crate::confirm::{assess_goal_risk, assess_shell_risk};
use crate::prompts::{
    ANIMATION_WRITER_PROMPT, CORE_SYSTEM_PROMPT, FAST_LITE_SYSTEM_PROMPT, build_turn_prompt,
    step_status_caption, truncate_text,
};
use crate::providers::{
    MultiProviderEngine, discover_all_providers, format_provider_status, provider_tier_badge,
};
use crate::routing::{
    find_generic_edit_fallback, format_used_providers, goal_looks_like_memory_query,
    goal_looks_like_short_followup, goal_needs_deep_execution, goal_needs_pre_turn_dec2,
    is_affirmative_override, is_cancel_reply,
};
use crate::steps::{answer_display_secs, is_long_readable_answer};
use crate::tools::{
    AgentPlan, AgentStep, OpenWindowInfo, StreamingStepScanner, current_non_self_foreground_hwnd,
    discover_installed_apps, enumerate_open_windows, execute_input_step, execute_shell_command,
    focus_open_window, is_current_process_elevated, is_window_elevated, parse_agent_plan,
    parse_hotkey, resolve_click_id, resolve_click_name, restore_focus, run_click_visual_targets,
    run_watch_region, switch_to_tab_or_window, try_pure_app_open, try_safe_mid_speech_preexec,
};
use anyhow::{Result, anyhow};
use base64::Engine as _;
use jarvis_core::{
    ActionMode, ConversationMemory, DesktopBrain, InkMotion, IslandPhase, JarvisConfig,
    ModelEffort, PendingConfirmation, ProviderKind, ReflexIntent, ReflexMatcher, RunRecord,
    ScreenAnnotation, SessionArchive, SharedIslandState,
};
use jarvis_decisions::SystemOneEngine;
use jarvis_input::{
    UserYieldMonitor, click_at, double_click_at, drag_path, execute_quick_action,
    get_physical_cursor_pos, middle_click_at, notify_virtual_click, right_click_at, send_combo,
    type_unicode,
};
use jarvis_uia::{
    UiSnapshot, capture_window_snapshot, find_element_by_name, try_invoke_element_at,
};
use jarvis_vision::{
    LumaThumb, ScreenRect, capture_luma_thumb, capture_region_rgb, compare_thumbs, draw_coord_grid,
    draw_som_grid_crop, enumerate_sensitive_window_rects, foreground_window_rect,
    format_compact_ocr, ocr_captured_image, primary_screen_rect, primary_work_area_rect,
    redact_rects_in_image, resolve_adaptive_preset, wait_for_visual_change, window_rect_for_hwnd,
};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Optional host callback for full-screen dynamic annotations (`None` = clear all).
pub type AnnotationHookFn = fn(Option<ScreenAnnotation>, bool);

static ANNOTATION_HOOK: OnceLock<AnnotationHookFn> = OnceLock::new();

pub fn set_annotation_hook(hook: AnnotationHookFn) {
    let _ = ANNOTATION_HOOK.set(hook);
}

pub(crate) fn emit_annotation(ann: Option<ScreenAnnotation>, clear_previous: bool) {
    if let Some(hook) = ANNOTATION_HOOK.get() {
        hook(ann, clear_previous);
    }
}
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortReason {
    Cancelled,
    UserYield,
    AntiCheat,
}

#[derive(Debug, Clone)]
enum StepOutcome {
    Continue,
    Done(String),
    AwaitUser(String),
    StopBatch,
    Abort(AbortReason),
}

struct TurnExecContext {
    win_rect: ScreenRect,
    uia_snap: Option<UiSnapshot>,
    target_hwnd: isize,
    shield_on: bool,
    sys1: SystemOneEngine,
    focus_restored: bool,
    did_mutate_desktop: bool,
    did_non_setup_action: bool,
    did_verified_visual_change: bool,
    executed_action_count: usize,
    feedback_lines: Vec<String>,
    last_no_effect: Option<(i32, i32, String)>,
    requested_screenshot: Option<(Option<String>, Option<[i32; 4]>, bool)>,
    needs_visual_verify: bool,
    pre_llm_at: Instant,
    pre_llm_fg: Option<isize>,
    pre_llm_thumb: Option<LumaThumb>,
    stale_checked: bool,
    approved_destructive: bool,
}

/// Structured outcome of a background deep task delegated from Live Mode.
#[derive(Debug, Clone)]
pub enum LiveDeepTaskResult {
    /// Task genuinely ran to completion with its real summary (`show_reader_card` = long readable answer).
    Completed {
        summary: String,
        show_reader_card: bool,
    },
    /// Another background task was already running (`replace_running == false`), so this
    /// instruction was cleanly queued via live steering — NEVER emit a fake `COMPLETED`!
    Steered(String),
    /// Task paused cleanly on a `Deny / Allow` confirmation card awaiting user approval.
    NeedsConfirmation(String),
}

/// Autonomous multi-provider desktop agent orchestrator with:
/// - Full compact unfiltered UIA DOM + live browser `TABS` + `OPEN WINDOWS`
/// - Adaptive `96p–720p` + `region` Privacy-Shielded screenshots (0-screenshot UIA-first default)
/// - Real System One AI sensors (`gemini-decision-2` UI candidate picker & post-action screen verifier + `TypeSafe Jev` visual Box grounding)
/// - Pipelined streaming step execution on warm ACP sessions
/// - Clean human-readable Execution Trace (no internal `Turn X/12` / `Plan` noise)
#[derive(Clone)]
pub struct JarvisOrchestrator {
    state: SharedIslandState,
    sys1: Arc<Mutex<SystemOneEngine>>,
    reflexes: Arc<ReflexMatcher>,
    cfg: Arc<Mutex<JarvisConfig>>,
    user_yield: Option<Arc<UserYieldMonitor>>,
    anticheat_active: Arc<Mutex<Option<String>>>,
    task_cancel: Arc<AtomicBool>,
    engine: MultiProviderEngine,
    archive: Arc<Mutex<SessionArchive>>,
    /// YourJarvis's own living brain (`profile` + `playbooks` + `episodes` + Hybrid RAG + read-only vault).
    brain: Arc<Mutex<DesktopBrain>>,
    /// Persistent cross-restart conversation memory (last 200 compact exchanges, secret-redacted).
    conversation_memory: Arc<Mutex<ConversationMemory>>,
    /// Standing behavioral directives saved by the user/AI (persisted to `directives.json`).
    directives: Arc<Mutex<Vec<String>>>,
    /// Session-scoped risk allowlist (lowercase process names like `whatsapp.exe`) so approving
    /// once in an app doesn't re-lock every follow-up message/edit in the same session.
    approved_risk_apps: Arc<Mutex<HashSet<String>>>,
    /// `(tasks_since_rotate, screenshots_since_rotate)` — rotates ACP before stale images slow it down.
    acp_budget: Arc<Mutex<(u32, u32)>>,
    /// Active `(run_seq, goal)` while working so mid-task voice/text redirects preserve the
    /// interrupted goal and finish it with the user's correction instead of stopping half-way.
    in_progress_goal: Arc<Mutex<Option<(u64, String)>>>,
    /// When the AI calls `ask_user`, holds `(original_goal, question)` so the user's next
    /// voice/text reply resumes the original task seamlessly instead of starting from scratch.
    waiting_user_task: Arc<Mutex<Option<(String, String)>>>,
    /// Follow-up context bridge: if the AI ended a turn with a clarifying question (`?`) via
    /// `done` instead of `ask_user`, holds `(original_goal, question, timestamp)` for 5 minutes
    /// so short user replies ("hə", "ele acig tabdaki") never lose the active task.
    last_open_question: Arc<Mutex<Option<(String, String, Instant)>>>,
    /// Continuous Mission Memory (Skydive-style): remembers the overarching mission of the
    /// active conversation (until `New Task` or 12 min idle) so helper hints like
    /// "onu bağlayasan bəlkə" complete the hint AND finish the overarching mission!
    active_mission: Arc<Mutex<Option<(String, Instant)>>>,
    /// Non-cancelling Live User Steering queue (Benson-style): typing or speaking mid-task
    /// queues instructions here instead of cancelling the active task, so the running loop
    /// pivots cleanly on the next turn without losing context or work.
    pending_steering: Arc<Mutex<Vec<String>>>,
    run_lock: Arc<tokio::sync::Mutex<()>>,
    run_seq: Arc<AtomicU64>,
}

fn directives_file_path() -> PathBuf {
    JarvisConfig::data_dir().join("directives.json")
}

fn load_saved_directives() -> Vec<String> {
    std::fs::read_to_string(directives_file_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

fn save_directives(list: &[String]) {
    let path = directives_file_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(body) = serde_json::to_string_pretty(list) {
        let _ = std::fs::write(path, body);
    }
}

impl JarvisOrchestrator {
    pub fn new(
        state: SharedIslandState,
        sys1: SystemOneEngine,
        reflexes: ReflexMatcher,
        cfg: Arc<Mutex<JarvisConfig>>,
        user_yield: Option<Arc<UserYieldMonitor>>,
        anticheat_active: Arc<Mutex<Option<String>>>,
        task_cancel: Arc<AtomicBool>,
    ) -> Self {
        let loaded_archive = SessionArchive::load();
        let initial_sessions = loaded_archive.sessions.clone();
        let session_id = SessionArchive::new_session_id();
        let loaded_directives = load_saved_directives();
        let vault_path = cfg.lock().knowledge_vault_path.clone();
        let loaded_brain = DesktopBrain::load(&vault_path);
        let initial_brain_summary = loaded_brain.summary(&loaded_directives);
        let engine = MultiProviderEngine::new();
        let initial_quota_summary = engine.api_quota_summary(&cfg.lock());
        state.update(|s| {
            s.current_session_id = session_id;
            s.saved_sessions = initial_sessions;
            s.brain = initial_brain_summary;
            s.api_quota_summary = initial_quota_summary;
        });

        Self {
            state,
            sys1: Arc::new(Mutex::new(sys1)),
            reflexes: Arc::new(reflexes),
            cfg,
            user_yield,
            anticheat_active,
            task_cancel,
            engine,
            archive: Arc::new(Mutex::new(loaded_archive)),
            brain: Arc::new(Mutex::new(loaded_brain)),
            conversation_memory: Arc::new(Mutex::new(ConversationMemory::load())),
            directives: Arc::new(Mutex::new(loaded_directives)),
            approved_risk_apps: Arc::new(Mutex::new(HashSet::new())),
            acp_budget: Arc::new(Mutex::new((0, 0))),
            in_progress_goal: Arc::new(Mutex::new(None)),
            waiting_user_task: Arc::new(Mutex::new(None)),
            last_open_question: Arc::new(Mutex::new(None)),
            active_mission: Arc::new(Mutex::new(None)),
            pending_steering: Arc::new(Mutex::new(Vec::new())),
            run_lock: Arc::new(tokio::sync::Mutex::new(())),
            run_seq: Arc::new(AtomicU64::new(0)),
        }
    }

    fn clear_in_progress(&self, seq: u64) {
        let mut g = self.in_progress_goal.lock();
        if g.as_ref().is_some_and(|(s, _)| *s == seq) {
            *g = None;
        }
    }

    fn sync_brain_state(&self) {
        let dirs = self.directives.lock().clone();
        let summary = self.brain.lock().summary(&dirs);
        self.state.update(|s| s.brain = summary);
    }

    pub fn sync_api_quota_state(&self) {
        let cfg_snap = self.cfg.lock().clone();
        let summary = self.engine.api_quota_summary(&cfg_snap);
        self.state.update(|s| s.api_quota_summary = summary);
    }

    pub fn add_brain_fact(&self, fact: &str) {
        if self.brain.lock().add_fact(fact) {
            self.sync_brain_state();
        }
    }

    pub fn delete_brain_fact(&self, fact: &str) {
        if self.brain.lock().delete_fact(fact) {
            self.sync_brain_state();
        }
    }

    pub fn delete_playbook_lesson(&self, app: &str, lesson: &str) {
        if self.brain.lock().delete_playbook_lesson(app, lesson) {
            self.sync_brain_state();
        }
    }

    pub fn delete_directive(&self, rule: &str) {
        let target = rule.trim();
        let changed = {
            let mut g = self.directives.lock();
            let before = g.len();
            g.retain(|r| r != target);
            if g.len() != before {
                save_directives(&g);
                true
            } else {
                false
            }
        };
        if changed {
            self.sync_brain_state();
        }
    }

    pub fn clear_brain_episodes(&self) {
        self.brain.lock().clear_episodes();
        self.sync_brain_state();
    }

    pub fn reload_system_one(&self, cfg: &JarvisConfig) {
        let updated = SystemOneEngine::from_config(cfg);
        let badge = updated.status_badge().to_string();
        *self.sys1.lock() = updated;
        self.brain.lock().set_vault_path(&cfg.knowledge_vault_path);
        self.sync_brain_state();
        let providers = discover_all_providers(cfg);
        let selected = providers.iter().find(|p| p.kind == cfg.provider);
        let status = format_provider_status(cfg.provider, selected, false);
        let quota_summary = self.engine.api_quota_summary(cfg);
        self.state.update(|s| {
            s.tier_badge = badge;
            s.provider = cfg.provider;
            s.provider_status = status;
            s.api_quota_summary = quota_summary;
            s.providers = providers;
        });
    }

    pub async fn refresh_providers(&self) {
        let cfg_snap = self.cfg.lock().clone();
        let active_kind = cfg_snap.provider;
        let cfg_for_probe = cfg_snap.clone();
        let mut providers =
            tokio::task::spawn_blocking(move || discover_all_providers(&cfg_for_probe))
                .await
                .unwrap_or_else(|_| discover_all_providers(&cfg_snap));

        let acp_connected = self.engine.is_acp_connected(active_kind).await;
        if acp_connected {
            let live_models = self.engine.discovered_acp_models(active_kind).await;
            if !live_models.is_empty()
                && let Some(entry) = providers.iter_mut().find(|p| p.kind == active_kind)
            {
                for live in live_models {
                    if !entry
                        .models
                        .iter()
                        .any(|m| m.id.eq_ignore_ascii_case(&live.id))
                    {
                        entry.models.push(live);
                    }
                }
            }
        }

        let selected = providers.iter().find(|p| p.kind == active_kind);
        let status = format_provider_status(active_kind, selected, acp_connected);
        let quota_summary = self.engine.api_quota_summary(&cfg_snap);

        self.state.update(|s| {
            s.provider = active_kind;
            s.provider_status = status;
            s.api_quota_summary = quota_summary;
            s.providers = providers;
        });
    }

    pub async fn reload_config(&self, cfg: &JarvisConfig) {
        let prev_provider = {
            let mut guard = self.cfg.lock();
            let prev = guard.provider;
            *guard = cfg.clone();
            prev
        };

        let updated = SystemOneEngine::from_config(cfg);
        let badge = updated.status_badge().to_string();
        *self.sys1.lock() = updated;
        self.state.update(|s| {
            s.tier_badge = badge;
            s.provider = cfg.provider;
        });

        let model = cfg.effective_model();
        if prev_provider != cfg.provider {
            self.engine.shutdown().await;
            if AcpClient::is_available_for(cfg.provider) {
                self.state.update(|s| {
                    s.provider_status = format!("Connecting {}…", cfg.provider.display_name());
                });
                if let Err(err) = self
                    .engine
                    .prewarm_acp_session(
                        cfg.provider,
                        CORE_SYSTEM_PROMPT,
                        &model,
                        cfg.model_effort,
                    )
                    .await
                {
                    tracing::warn!(
                        provider = %cfg.provider.id(),
                        "ACP prewarm after config reload failed: {err:#}"
                    );
                }
            }
        } else if AcpClient::supports_acp(cfg.provider) {
            self.engine
                .sync_acp_model_and_effort(cfg.provider, &model, cfg.model_effort)
                .await;
        }

        self.refresh_providers().await;
    }

    /// Pre-warms universal Windows app catalog (`shell:AppsFolder` + Win32) AND persistent ACP
    /// session (`session/new` + `session/set_model`) concurrently on startup.
    pub async fn warm_connect(&self) {
        // Warm Windows StartApps / Store catalog in background so `open_app` has 0ms discovery lag.
        tokio::task::spawn_blocking(|| {
            let _ = discover_installed_apps();
        });

        self.refresh_providers().await;

        let (active_kind, model, effort) = {
            let g = self.cfg.lock();
            (g.provider, g.effective_model(), g.model_effort)
        };
        if !AcpClient::supports_acp(active_kind) {
            return;
        }

        if !AcpClient::is_available_for(active_kind) {
            self.state.update(|s| {
                s.provider = active_kind;
                s.provider_status = if active_kind == ProviderKind::Antigravity {
                    "Antigravity · Offline (run agy login)".into()
                } else {
                    format!("{} · Not Installed", active_kind.display_name())
                };
            });
            return;
        }

        self.state.update(|s| {
            s.provider = active_kind;
            s.provider_status = format!("Connecting {}…", active_kind.display_name());
        });

        match self
            .engine
            .prewarm_acp_session(active_kind, CORE_SYSTEM_PROMPT, &model, effort)
            .await
        {
            Ok(()) => {
                self.refresh_providers().await;
            }
            Err(err) => {
                tracing::warn!(
                    provider = %active_kind.id(),
                    "ACP warm connect/prewarm failed: {err:#}"
                );
                self.refresh_providers().await;
                self.state.update(|s| {
                    s.provider_status = if active_kind == ProviderKind::Antigravity {
                        "Antigravity · Offline (run agy login)".into()
                    } else {
                        format!("{} · Offline", active_kind.display_name())
                    };
                });
            }
        }
    }

    pub async fn new_session(&self) {
        self.run_seq.fetch_add(1, Ordering::SeqCst);
        self.task_cancel.store(true, Ordering::SeqCst);

        self.engine.reset_session().await;
        self.approved_risk_apps.lock().clear();
        *self.acp_budget.lock() = (0, 0);
        *self.in_progress_goal.lock() = None;
        *self.waiting_user_task.lock() = None;
        *self.last_open_question.lock() = None;
        *self.active_mission.lock() = None;
        self.conversation_memory.lock().clear();
        emit_annotation(None, true);

        let next_id = SessionArchive::new_session_id();
        self.state.update(|s| {
            s.phase = if s.voice_active {
                IslandPhase::Listening
            } else {
                IslandPhase::Ambient
            };
            s.status_line = if s.voice_active {
                format!("Voice Live ({})", s.voice_language.badge())
            } else {
                "Ready".into()
            };
            s.current_session_id = next_id;
            s.active_goal.clear();
            s.answer_text.clear();
            s.live_transcript.clear();
            s.last_error = None;
            s.timeline.clear();
            s.history.clear();
        });
    }

    pub fn delete_saved_session(&self, session_id: &str) {
        let updated = {
            let mut arc = self.archive.lock();
            arc.delete_session(session_id);
            let _ = arc.save();
            arc.sessions.clone()
        };
        self.state.update(|s| {
            s.saved_sessions = updated;
        });
    }

    pub fn clear_all_history(&self) {
        {
            let mut arc = self.archive.lock();
            arc.clear_all();
            let _ = arc.save();
        }
        self.state.update(|s| {
            s.saved_sessions.clear();
            s.history.clear();
        });
    }

    pub fn load_saved_session(&self, session_id: &str) {
        let found = self.archive.lock().find_session(session_id).cloned();
        let Some(sess) = found else {
            return;
        };
        self.state.update(|s| {
            s.current_session_id = sess.id.clone();
            s.history = sess.runs.clone();
            s.active_goal.clear();
            s.answer_text.clear();
            s.timeline.clear();
            s.last_error = None;
            s.status_line = format!("Loaded session ({})", sess.started_at);
        });
    }

    pub async fn shutdown(&self) {
        self.task_cancel.store(true, Ordering::SeqCst);
        self.engine.shutdown().await;
    }

    /// Executes a spoken or typed user goal end-to-end.
    pub async fn execute_goal(&self, goal: String, target_hwnd: isize) {
        self.execute_goal_inner(goal, target_hwnd, None, false).await;
    }

    /// Executes a user goal with an optional mid-speech pre-execution note so the planner continues
    /// smoothly without duplicating an already-opened/focused window.
    pub async fn execute_goal_with_hint(
        &self,
        goal: String,
        target_hwnd: isize,
        pre_exec_hint: Option<String>,
    ) {
        self.execute_goal_inner(goal, target_hwnd, pre_exec_hint, false)
            .await;
    }

    /// Approves and executes the currently pending risk-gated goal (`DEC-2` safety override).
    pub async fn approve_pending(&self, target_hwnd: isize) {
        let pending = self.state.read().pending_confirmation.clone();
        let Some(p) = pending else {
            return;
        };
        self.state.update(|s| s.pending_confirmation = None);
        self.execute_goal_inner(p.goal, target_hwnd, None, true).await;
    }

    /// Dismisses the pending risk-gated confirmation without executing it.
    pub fn cancel_pending(&self) {
        self.state.update(|s| {
            s.pending_confirmation = None;
            s.phase = if s.voice_active {
                IslandPhase::Listening
            } else {
                IslandPhase::Ambient
            };
            s.status_line = "Cancelled".into();
        });
    }

    async fn execute_goal_inner(
        &self,
        goal: String,
        target_hwnd: isize,
        pre_exec_hint: Option<String>,
        mut bypass_destructive_gate: bool,
    ) {
        let mut trimmed = goal.trim().to_string();
        if trimmed.is_empty() {
            self.state.update(|s| s.phase = IslandPhase::Ambient);
            return;
        }

        // If a destructive-action confirmation is waiting, accept verbal/typed yes/cancel cleanly!
        if !bypass_destructive_gate
            && let Some(pending) = self.state.read().pending_confirmation.clone()
        {
            if is_affirmative_override(&trimmed) {
                self.state.update(|s| s.pending_confirmation = None);
                trimmed = pending.goal;
                bypass_destructive_gate = true;
            } else if is_cancel_reply(&trimmed) {
                self.cancel_pending();
                return;
            } else {
                // User gave a brand-new unrelated command; clear old pending prompt.
                self.state.update(|s| s.pending_confirmation = None);
            }
        }

        // Tier 0: 0ms multilingual Stop/Hold safety reflexes.
        if let Some(intent) = self.reflexes.classify(&trimmed) {
            if intent == ReflexIntent::Stop {
                self.task_cancel.store(true, Ordering::SeqCst);
            }
            self.state
                .push_step("Tier 0", format!("Reflex {:?} (\"{}\")", intent, trimmed), 0);
            self.state.update(|s| {
                s.phase = IslandPhase::Answer;
                s.status_line = "Stopped · 0 ms".into();
                s.answer_text = format!("Instant reflex: {:?} (\"{}\")", intent, trimmed);
            });
            let seq = self.run_seq.fetch_add(1, Ordering::SeqCst) + 1;
            self.schedule_auto_collapse(seq, Duration::from_secs(4));
            return;
        }

        // Anti-Cheat Auto-Sleep Safety Gate.
        if let Some(ac) = self.anticheat_active.lock().clone() {
            self.state
                .push_step("Safety", format!("Paused for Anti-Cheat ({ac})"), 0);
            self.state.update(|s| {
                s.phase = IslandPhase::Answer;
                s.status_line = "Anti-Cheat Guard".into();
                s.answer_text = format!(
                    "Automated input is paused while {ac} is running to protect your game account."
                );
            });
            let seq = self.run_seq.fetch_add(1, Ordering::SeqCst) + 1;
            self.schedule_auto_collapse(seq, Duration::from_secs(6));
            return;
        }

        // Non-Cancelling Live User Steering (Benson-style): if a task is ALREADY actively
        // running (not paused on `ask_user`), queue the user's new typed/spoken instruction
        // into `pending_steering` instead of killing the active task!
        if self.in_progress_goal.lock().is_some() && self.waiting_user_task.lock().is_none() {
            // Ignore tiny 1-word trailing STT noise (e.g. "Bu", "Hə", "Ə") during an active run
            // so accidental mic tail fragments never interrupt a working batch!
            let clean_len = trimmed.chars().filter(|c| c.is_alphanumeric()).count();
            if clean_len <= 3 {
                return;
            }
            self.pending_steering.lock().push(trimmed.clone());
            self.state.push_step(
                "Live Steering",
                truncate_text(&trimmed, 72),
                0,
            );
            self.state.update(|s| {
                s.phase = IslandPhase::Working;
                s.status_line = format!("Steering: {}", truncate_text(&trimmed, 46));
            });
            return;
        }

        let waiting_resume = self.waiting_user_task.lock().take();
        let open_q_resume = if waiting_resume.is_none() {
            let mut g = self.last_open_question.lock();
            g.take().filter(|(orig, _, ts)| {
                ts.elapsed() < Duration::from_secs(300)
                    && trimmed.chars().count() <= 100
                    && !trimmed.eq_ignore_ascii_case(orig)
            })
        } else {
            *self.last_open_question.lock() = None;
            None
        };
        let is_user_reply_resume = waiting_resume.is_some() || open_q_resume.is_some();
        if waiting_resume.is_some() {
            emit_annotation(None, true);
        }
        let (root_goal, redirected_from): (String, Option<String>) =
            if let Some((orig_goal, asked_q)) = waiting_resume {
                (
                    orig_goal.clone(),
                    Some(format!(
                        "{orig_goal} (you previously asked: \"{asked_q}\" and the user just answered below — resume and finish the original task!)"
                    )),
                )
            } else if let Some((orig_goal, asked_q, _)) = open_q_resume {
                (
                    orig_goal.clone(),
                    Some(format!(
                        "{orig_goal} (your previous reply asked: \"{asked_q}\" and the user just answered below — continue and finish the original task instead of asking what to do next!)"
                    )),
                )
            } else {
                let g = self.in_progress_goal.lock();
                let prev = g
                    .as_ref()
                    .and_then(|(_, p)| (!p.eq_ignore_ascii_case(&trimmed)).then(|| p.clone()));
                (trimmed.clone(), prev)
            };

        // Continuous Mission Memory: carry the overarching mission across helper hints/corrections
        // ("onu bağlayasan bəlkə", "biraz aşağıda", "altdakı") until `New Task` or a brand-new goal.
        let active_mission_ctx: Option<String> = {
            let mut m = self.active_mission.lock();
            let existing = m
                .as_ref()
                .filter(|(_, ts)| ts.elapsed() < Duration::from_secs(720))
                .map(|(g, _)| g.clone());
            let is_hint_or_followup = is_user_reply_resume
                || redirected_from.is_some()
                || goal_looks_like_short_followup(&trimmed);
            if is_hint_or_followup {
                if let Some(ref cur) = existing {
                    *m = Some((cur.clone(), Instant::now()));
                }
                existing.filter(|g| !g.eq_ignore_ascii_case(&trimmed))
            } else {
                *m = Some((trimmed.clone(), Instant::now()));
                None
            }
        };

        let my_seq = self.run_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.task_cancel.store(true, Ordering::SeqCst);
        let _run_guard = self.run_lock.lock().await;
        if self.run_seq.load(Ordering::SeqCst) != my_seq {
            return;
        }

        *self.in_progress_goal.lock() = Some((my_seq, trimmed.clone()));
        self.pending_steering.lock().clear();
        self.task_cancel.store(false, Ordering::SeqCst);
        if let Some(ref y) = self.user_yield {
            y.reset_yield();
        }

        let goal_t0 = Instant::now();
        let initial_cfg = self.cfg.lock().clone();
        let mode = initial_cfg.action_mode;
        let shield_on = initial_cfg.privacy_shield;
        let sys1 = self.sys1.lock().clone();
        let default_badge = sys1.status_badge().to_string();

        let prev_model = initial_cfg.effective_model();
        self.state.update(|s| {
            if !s.active_goal.is_empty() && (!s.timeline.is_empty() || !s.answer_text.is_empty()) {
                let prev_ms: u64 = s.timeline.iter().map(|t| t.duration_ms).sum();
                s.history.push(RunRecord {
                    goal: s.active_goal.clone(),
                    status_line: s.status_line.clone(),
                    answer_text: s.answer_text.clone(),
                    duration_ms: prev_ms,
                    provider_label: format!("{} · {}", s.provider.display_name(), prev_model),
                    steps: s.timeline.clone(),
                });
                if s.history.len() > 12 {
                    let excess = s.history.len() - 12;
                    s.history.drain(..excess);
                }
            }
            s.phase = IslandPhase::Working;
            s.active_goal = trimmed.clone();
            s.answer_text.clear();
            s.timeline.clear();
            s.status_line = "Thinking…".into();
            s.last_error = None;
        });

        // Concurrent preparation: optional t=0 instant pre-focus + OS windows + UIA DOM +
        // physical cursor position + Admin UIPI check + conditional DEC-2 / embedding (0ms Turn-1
        // start on normal commands — never blocks Turn 1 unnecessarily!).
        let has_active_directives = !self.directives.lock().is_empty();
        // Tier-0 ~15ms pure app-open fast path (0 LLM calls) for single-app open commands
        // like "whatsap ac", "operani ac", "discord ac" (skipped if directives or user-reply resume).
        if !has_active_directives && !is_user_reply_resume && mode == ActionMode::Act {
            let goal_c = trimmed.clone();
            if let Ok(Some((summary, opened_hwnd))) =
                tokio::task::spawn_blocking(move || try_pure_app_open(&goal_c)).await
            {
                let ms = goal_t0.elapsed().as_millis() as u64;
                if opened_hwnd != 0 {
                    self.state.update(|s| s.target_hwnd = opened_hwnd);
                }
                self.state
                    .push_step("Instant Open (0-LLM)", summary.clone(), ms);
                self.finish_done(
                    summary,
                    goal_t0,
                    &default_badge,
                    my_seq,
                    true,
                    Some("Instant Open (0-LLM)".into()),
                    &root_goal,
                );
                return;
            }
        }
        let allow_written_preexec = pre_exec_hint.is_none()
            && mode == ActionMode::Act
            && !has_active_directives
            && !is_user_reply_resume;
        let goal_for_preexec = trimmed.clone();
        let self_is_admin = is_current_process_elevated();
        let obs_fut = async {
            let fast = tokio::task::spawn_blocking(move || {
                let t0_pre = Instant::now();
                let pre_res = if allow_written_preexec {
                    try_safe_mid_speech_preexec(&goal_for_preexec)
                } else {
                    None
                };
                let pre_ms = t0_pre.elapsed().as_millis() as u64;
                let eff_hwnd = pre_res
                    .as_ref()
                    .map(|(_, h)| *h)
                    .filter(|&h| h != 0)
                    .unwrap_or(target_hwnd);
                let cursor_pos = get_physical_cursor_pos();
                let target_elevated = !self_is_admin && is_window_elevated(eff_hwnd);
                let windows = enumerate_open_windows();
                (windows, pre_res, pre_ms, eff_hwnd, cursor_pos, target_elevated)
            })
            .await;

            match fast {
                Ok((windows, pre_res, pre_ms, eff_hwnd, cursor_pos, target_elevated)) => {
                    // Cap Turn-1 UIA snapshot to 300ms so slow Electron/WebView2 windows
                    // (WhatsApp/Opera/Antigravity) NEVER stall first-action latency by 2-3s!
                    let uia = tokio::time::timeout(
                        Duration::from_millis(300),
                        tokio::task::spawn_blocking(move || {
                            capture_window_snapshot(eff_hwnd, 180).ok()
                        }),
                    )
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .flatten();
                    Ok((windows, uia, pre_res, pre_ms, eff_hwnd, cursor_pos, target_elevated))
                }
                Err(e) => Err(e),
            }
        };
        let run_pre_dec2 = goal_needs_pre_turn_dec2(&trimmed);
        let route_fut = async {
            if !run_pre_dec2 {
                return (Ok(Ok(None)), 0u64);
            }
            let t0 = Instant::now();
            let res = tokio::time::timeout(
                Duration::from_millis(280),
                sys1.route_utterance(&trimmed),
            )
            .await;
            (res, t0.elapsed().as_millis() as u64)
        };
        let should_embed_query =
            self.brain.lock().should_run_semantic_query() && goal_looks_like_memory_query(&trimmed);
        let embed_fut = async {
            if !should_embed_query {
                return None;
            }
            sys1.embed_query(&trimmed, Duration::from_millis(320))
                .await
                .ok()
                .flatten()
        };
        let ready_fut = self.ensure_provider_ready(&initial_cfg);

        let (obs_res, (route_res, route_ms), query_embed_opt, ready_res) =
            tokio::join!(obs_fut, route_fut, embed_fut, ready_fut);

        if let Some(reason) = self.check_abort() {
            if reason == AbortReason::UserYield && self.wait_out_user_pause().await {
                // Human stopped moving for 1.2s — resume smoothly!
            } else {
                self.restore_badge(&default_badge);
                self.handle_abort(reason, my_seq);
                return;
            }
        }

        // Apply System One (`gemini-decision-2`) destructive guard or single-key reflex when high-confidence.
        let fg_process_key: String = obs_res
            .as_ref()
            .ok()
            .and_then(|(_, uia, _, _, _, _, _)| {
                uia.as_ref().map(|u| u.process_name.to_ascii_lowercase())
            })
            .or_else(|| {
                obs_res.as_ref().ok().and_then(|(wins, _, _, _, _, _, _)| {
                    wins.iter()
                        .find(|w| w.is_foreground)
                        .map(|w| w.process_name.to_ascii_lowercase())
                })
            })
            .unwrap_or_default();

        if bypass_destructive_gate && !fg_process_key.is_empty() {
            // Remember user's risk approval for this app during the current session so follow-up
            // edits/messages don't repeatedly re-lock at 94%.
            self.approved_risk_apps.lock().insert(fg_process_key.clone());
        }
        let app_already_approved = !fg_process_key.is_empty()
            && self.approved_risk_apps.lock().contains(&fg_process_key);

        // Instant deterministic Send / Confirm safety gate (works even if DEC-2 is offline).
        if !bypass_destructive_gate
            && !app_already_approved
            && mode != ActionMode::Guide
            && let Some(local_risk) = assess_goal_risk(&trimmed)
        {
            let pct = (local_risk.prob * 100.0).round();
            self.state.push_step(
                "Send / Confirm",
                format!("Awaiting approval ({pct:.0}% risk)"),
                0,
            );
            self.state.update(|s| {
                s.phase = IslandPhase::Answer;
                s.status_line = format!("Confirm · {pct:.0}%");
                s.pending_confirmation = Some(PendingConfirmation {
                    goal: trimmed.clone(),
                    risk_prob: local_risk.prob,
                    reason: local_risk.reason.clone(),
                });
                s.answer_text = local_risk.reason;
            });
            self.clear_in_progress(my_seq);
            return;
        }

        if let Ok(Ok(Some(route))) = route_res {
            if !bypass_destructive_gate
                && !app_already_approved
                && route.is_destructive_prob >= 0.80
                && mode != ActionMode::Guide
            {
                let pct = (route.is_destructive_prob * 100.0).round();
                self.state.push_step(
                    "DEC-2 Guard",
                    format!("Awaiting approval ({pct:.0}% risk)"),
                    route_ms,
                );
                self.state.update(|s| {
                    s.phase = IslandPhase::Answer;
                    s.status_line = format!("Approval needed · {pct:.0}%");
                    s.pending_confirmation = Some(PendingConfirmation {
                        goal: trimmed.clone(),
                        risk_prob: route.is_destructive_prob as f32,
                        reason: format!(
                            "Risk detected ({pct:.0}%): \"{trimmed}\". Click Approve & Run or say \"göndər / bəli / yes\" to proceed."
                        ),
                    });
                    s.answer_text = format!(
                        "Approval needed ({pct:.0}% risk) before executing: \"{}\". Click Approve & Run below or reply \"göndər / bəli / yes\" to confirm.",
                        trimmed
                    );
                });
                self.clear_in_progress(my_seq);
                return;
            }
            if !has_active_directives
                && route.quick_action != "complex_plan"
                && route.quick_action_prob >= 0.84
                && mode == ActionMode::Act
                && redirected_from.is_none()
                && !is_user_reply_resume
                && active_mission_ctx.is_none()
            {
                let act = route.quick_action.clone();
                let executed = tokio::task::spawn_blocking(move || {
                    if target_hwnd != 0 {
                        restore_focus(target_hwnd);
                    }
                    execute_quick_action(&act)
                })
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or(false);
                if executed {
                    self.state.push_step(
                        "DEC-2 Action",
                        format!(
                            "{} ({:.0}%)",
                            route.quick_action,
                            route.quick_action_prob * 100.0
                        ),
                        route_ms,
                    );
                    self.finish_done(
                        format!(
                            "Executed `{}` ({:.0}%).",
                            route.quick_action,
                            route.quick_action_prob * 100.0
                        ),
                        goal_t0,
                        &default_badge,
                        my_seq,
                        true,
                        Some("DEC-2 Quick Action".into()),
                        &root_goal,
                    );
                    return;
                }
            }
        }

        if let Err(err) = ready_res {
            let msg = format!("{err:#}");
            let provider_name = initial_cfg.provider.display_name();
            self.state
                .push_step(format!("{provider_name} Error"), msg.clone(), 0);
            self.state.update(|s| {
                s.phase = IslandPhase::Answer;
                s.provider = initial_cfg.provider;
                s.provider_status = if initial_cfg.provider == ProviderKind::Antigravity {
                    "Antigravity · Offline (run agy login)".into()
                } else {
                    format!("{provider_name} · Unavailable")
                };
                s.status_line = format!("{provider_name} Unavailable");
                s.last_error = Some(msg.clone());
                s.answer_text = if initial_cfg.provider == ProviderKind::Antigravity {
                    format!(
                        "Antigravity ACP is offline. Run `agy login` in a terminal, or switch providers in Studio. ({msg})"
                    )
                } else {
                    format!("{provider_name} is not ready: {msg}")
                };
            });
            self.clear_in_progress(my_seq);
            self.schedule_auto_collapse(my_seq, Duration::from_secs(8));
            return;
        }

        let (
            mut cached_turn1_windows,
            mut cached_turn1_uia,
            written_pre_hint,
            eff_start_hwnd,
            mut cached_turn1_cursor,
            mut cached_turn1_elevated,
        ) = match obs_res {
            Ok((w, u, pre_res, pre_ms, eff_h, cur_pos, is_elev)) => {
                let hint = pre_res.map(|(desc, _)| {
                    self.state.push_step("Fast Start", desc.clone(), pre_ms);
                    desc
                });
                if is_elev {
                    self.state.push_step(
                        "Admin Guard",
                        "Target window is Administrator (UIPI blocks synthetic clicks)",
                        0,
                    );
                }
                (Some(w), u, hint, eff_h, cur_pos, is_elev)
            }
            Err(_) => (None, None, None, target_hwnd, None, false),
        };

        let max_turns: usize = if initial_cfg.max_turns == 0 {
            usize::MAX
        } else {
            initial_cfg.max_turns.max(4) as usize
        };

        // Note: ACP session rotation now happens asynchronously in the background AFTER
        // `finish_done` so Turn 1 never suffers a ~1-2s cold-start stall!

        let recent_history_snapshot: Vec<RunRecord> = {
            let s = self.state.read();
            let start = s.history.len().saturating_sub(8);
            s.history[start..].to_vec()
        };
        let brain_recalled = {
            let mut b = self.brain.lock();
            b.refresh_vault_incremental();
            let q_vec = query_embed_opt
                .as_ref()
                .map(|r| (r.model.as_str(), r.values.as_slice()));
            b.retrieve_hybrid(&trimmed, q_vec, 3, recent_history_snapshot.len().min(6))
        };
        let deep_goal = goal_needs_deep_execution(&trimmed);

        let mut active_target_hwnd = eff_start_hwnd;
        let combined_pre_hint = pre_exec_hint.or(written_pre_hint);
        let mut last_feedback = combined_pre_hint
            .map(|h| format!("ALREADY COMPLETED AT t=0: {h}. Continue directly from the remaining goal without repeating this step."))
            .unwrap_or_default();
        let mut last_no_effect: Option<(i32, i32, String)> = None;
        let mut requested_screenshot: Option<(Option<String>, Option<[i32; 4]>, bool)> = None;
        let mut last_thought = String::new();
        let mut any_desktop_mutation = false;
        let mut used_providers: Vec<String> = Vec::new();
        let mut consecutive_stalls: u32 = 0;
        let mut fast_visual_lane_active = false;
        let persistent_memory_block = self.conversation_memory.lock().format_recent_block(8);

        for turn in 1..=max_turns {
            if let Some(reason) = self.check_abort() {
                if reason == AbortReason::UserYield && self.wait_out_user_pause().await {
                    // Resumed after idle!
                } else {
                    self.restore_badge(&default_badge);
                    self.handle_abort(reason, my_seq);
                    return;
                }
            }

            // Drain any live user steering messages queued while the previous turn/step ran.
            let drained_steering: Vec<String> = {
                let mut q = self.pending_steering.lock();
                std::mem::take(&mut *q)
            };
            if !drained_steering.is_empty() {
                let joined = drained_steering.join(" | ");
                let note = format!(
                    "LIVE USER STEERING (HIGHEST PRIORITY — apply this update immediately to the ongoing task without restarting): {joined}"
                );
                if last_feedback.is_empty() {
                    last_feedback = note;
                } else {
                    last_feedback.push('\n');
                    last_feedback.push_str(&note);
                }
                requested_screenshot = Some((Some("360p".into()), None, false));
                self.state.update(|s| {
                    s.status_line = format!("Applying: {}", truncate_text(&joined, 44));
                });
            }

            let mut turn_cfg = self.cfg.lock().clone();
            // DEC-2 Smart Tiered Router (~150ms, 10,000 RPD free) + Sequential Multi-Key Pool:
            // - Straightforward 1–3 step OS/browser/visual UI (`simple_fast >= 72%`) ->
            //   `ApiTier::FastWorkhorse` (`gemini-3.5-flash-lite` + live 480p screenshot, 500 RPD x N,
            //   ~0.7s/turn, NEVER touches Hydrogen/Helium!). Stays in fast visual lane for Turn 1–3
            //   as long as every step makes real progress; escalates immediately on stall/no-effect!
            // - Smart single-turn reasoning/visual disambiguation (`complex_agent`, `!deep_goal`,
            //   `hybrid_fast_api` ON) -> `ApiTier::SmartDirect` (`gemini-4-hydrogen` -> `gemini-helium`
            //   with live 480p screenshot, sequential Key #1 -> #2 -> #3, 0ms skip when exhausted!).
            // - Heavy/multi-turn work (`deep_goal`: coding, Paint, Monkeytype, research, or Turn >= 4)
            //   -> straight to Antigravity ACP so we NEVER burn our 40xN/day Hydrogen+Helium pool!
            let orig_turn_cfg = turn_cfg.clone();
            let mut direct_api_tier: Option<ApiTier> = None;
            let mut use_fast_lite_prompt = false;
            if turn == 1
                && turn_cfg.provider == ProviderKind::Antigravity
                && !deep_goal
                && redirected_from.is_none()
                && !is_user_reply_resume
                && trimmed.chars().count() <= 240
            {
                if let Some(ref gem) = sys1.gemini {
                    let t_route = Instant::now();
                    let active_app = open_windows_hint_for_hwnd(active_target_hwnd);
                    match tokio::time::timeout(
                        Duration::from_millis(2000),
                        gem.classify_turn1_route(&trimmed, &active_app),
                    )
                    .await
                    {
                        Ok(Ok(decision)) => {
                            let route_ms = t_route.elapsed().as_millis() as u64;
                            if decision.route == "simple_fast" && decision.route_prob >= 0.72 {
                                direct_api_tier = Some(ApiTier::FastWorkhorse);
                                use_fast_lite_prompt = true;
                                fast_visual_lane_active = true;
                                turn_cfg.provider = ProviderKind::GeminiByok;
                                turn_cfg.custom_model = "gemini-3.5-flash-lite".into();
                                self.state.push_step(
                                    "DEC-2 Route",
                                    format!(
                                        "Visual Fast Lane ({:.0}%) → gemini-3.5-flash-lite",
                                        decision.route_prob * 100.0
                                    ),
                                    route_ms,
                                );
                            } else if turn_cfg.hybrid_fast_api {
                                direct_api_tier = Some(ApiTier::SmartDirect);
                                turn_cfg.provider = ProviderKind::GeminiByok;
                                turn_cfg.custom_model = "gemini-4-hydrogen".into();
                                self.state.push_step(
                                    "DEC-2 Route",
                                    format!(
                                        "Smart Direct ({:.0}%) → Hydrogen/Helium pool",
                                        decision.route_prob * 100.0
                                    ),
                                    route_ms,
                                );
                            }
                        }
                        _ if turn_cfg.hybrid_fast_api && trimmed.chars().count() <= 140 => {
                            // DEC-2 timed out/failed: fall back to ultra-fast visual Flash-Lite
                            // (500 RPD/key) instead of silently bypassing the Direct API pool!
                            direct_api_tier = Some(ApiTier::FastWorkhorse);
                            use_fast_lite_prompt = true;
                            fast_visual_lane_active = true;
                            turn_cfg.provider = ProviderKind::GeminiByok;
                            turn_cfg.custom_model = "gemini-3.5-flash-lite".into();
                            self.state.push_step(
                                "DEC-2 Fallback",
                                "Visual Fast Lane → gemini-3.5-flash-lite",
                                t_route.elapsed().as_millis() as u64,
                            );
                        }
                        _ => {}
                    }
                } else if turn_cfg.hybrid_fast_api && trimmed.chars().count() <= 140 {
                    direct_api_tier = Some(ApiTier::FastWorkhorse);
                    use_fast_lite_prompt = true;
                    fast_visual_lane_active = true;
                    turn_cfg.provider = ProviderKind::GeminiByok;
                    turn_cfg.custom_model = "gemini-3.5-flash-lite".into();
                }
            } else if (turn == 2 || turn == 3)
                && fast_visual_lane_active
                && turn_cfg.provider == ProviderKind::Antigravity
                && !deep_goal
                && last_no_effect.is_none()
            {
                // Continue 2–3 step visual flows (e.g., Turn 1 opened search/sidebar -> Turn 2
                // sees fresh screen and types query) on `gemini-3.5-flash-lite` (~0.7s, 0 Hydrogen)!
                direct_api_tier = Some(ApiTier::FastWorkhorse);
                use_fast_lite_prompt = true;
                turn_cfg.provider = ProviderKind::GeminiByok;
                turn_cfg.custom_model = "gemini-3.5-flash-lite".into();
            } else if turn >= 2 {
                fast_visual_lane_active = false;
            }
            let turn_badge = provider_tier_badge(turn_cfg.provider);
            let turn_provider_name = turn_cfg.provider.display_name();
            let turn_provider_label = format!(
                "{} · {}",
                turn_cfg.provider.display_name(),
                turn_cfg.effective_model()
            );
            if used_providers.last().map(String::as_str) != Some(turn_provider_label.as_str()) {
                used_providers.push(turn_provider_label);
            }

            self.state.update(|s| {
                s.tier_badge = turn_badge.into();
                s.provider = turn_cfg.provider;
                s.status_line = if turn == 1 {
                    "Thinking…".into()
                } else {
                    "Continuing…".into()
                };
            });

            // 1. Observe open windows + full unfiltered UIA snapshot + physical cursor + UIPI check.
            let hwnd_for_turn = active_target_hwnd;
            let (open_windows, uia_snap, user_cursor_pos, target_elevated): (
                Vec<OpenWindowInfo>,
                Option<UiSnapshot>,
                Option<(i32, i32)>,
                bool,
            ) = if turn == 1 && cached_turn1_windows.is_some() {
                (
                    cached_turn1_windows.take().unwrap_or_default(),
                    cached_turn1_uia.take(),
                    cached_turn1_cursor.take(),
                    std::mem::take(&mut cached_turn1_elevated),
                )
            } else {
                tokio::task::spawn_blocking(move || {
                    let wins = enumerate_open_windows();
                    let uia = capture_window_snapshot(hwnd_for_turn, 180).ok();
                    let cur = get_physical_cursor_pos();
                    let elev = !self_is_admin && is_window_elevated(hwnd_for_turn);
                    (wins, uia, cur, elev)
                })
                .await
                .unwrap_or_else(|_| (Vec::new(), None, None, false))
            };

            let target_win_hwnd = uia_snap.as_ref().map(|s| s.hwnd).unwrap_or(active_target_hwnd);
            if target_win_hwnd != 0 {
                active_target_hwnd = target_win_hwnd;
            }
            let win_rect = window_rect_for_hwnd(active_target_hwnd)
                .or_else(|| foreground_window_rect().map(|(_, r)| r))
                .unwrap_or_else(primary_screen_rect);

            // 2. Adaptive vision policy: ALWAYS give Direct API turns (`Flash-Lite` / `Hydrogen` /
            // `Helium`) a crisp 480p live screenshot right from Turn 1 (~20ms, ~258 tokens, Privacy
            // Shield masked) so the model SEES hidden panels, icons, popups, and real layout instead
            // of flying blind!
            let sparse_canvas = uia_snap
                .as_ref()
                .map(|s| s.elements.len() < 4)
                .unwrap_or(false);
            let explicit_req = requested_screenshot.take();
            let need_screenshot = explicit_req.is_some()
                || last_no_effect.is_some()
                || (turn >= 2 && sparse_canvas)
                || direct_api_tier.is_some();

            let mut som_crop_bounds: Option<ScreenRect> = None;
            let mut attached_rect = win_rect;
            let mut attached_res_label: Option<String> = None;
            let mut masked_count = 0usize;
            let mut jpeg_b64_opt: Option<String> = None;

            if need_screenshot {
                let (res_opt, region_opt, draw_grid) = explicit_req.unwrap_or_else(|| {
                    if direct_api_tier.is_some() {
                        (Some("480p".into()), None, false)
                    } else {
                        (None, None, false)
                    }
                });
                let (max_w, max_h, jpeg_q) = resolve_adaptive_preset(res_opt.as_deref());
                let cap_rect = region_opt
                    .map(|[x, y, w, h]| ScreenRect::new(x, y, w.max(16), h.max(16)))
                    .unwrap_or(win_rect);
                attached_rect = cap_rect;
                attached_res_label = Some(res_opt.unwrap_or_else(|| "360p".to_string()));

                let uia_password_rects: Vec<ScreenRect> = uia_snap
                    .as_ref()
                    .map(|snap| {
                        snap.password_rects
                            .iter()
                            .map(|r| ScreenRect::from_ltrb(r.left, r.top, r.right, r.bottom))
                            .collect()
                    })
                    .unwrap_or_default();

                let cap_out = tokio::task::spawn_blocking(move || -> Result<_> {
                    let mut img = capture_region_rgb(cap_rect, max_w, max_h)?;
                    let masked = if shield_on {
                        let mut sensitive = enumerate_sensitive_window_rects();
                        sensitive.extend(uia_password_rects);
                        redact_rects_in_image(&mut img, &sensitive)
                    } else {
                        0
                    };
                    if draw_grid {
                        draw_coord_grid(&mut img, 200);
                    }
                    Ok((img, masked))
                })
                .await;

                if let Ok(Ok((full_img, masked))) = cap_out {
                    masked_count = masked;
                    let jpeg_bytes = if let Some((mx, my, ref target_hint)) = last_no_effect.clone() {
                        if sys1.jev.is_some()
                            && mode == ActionMode::Act
                            && let Ok(full_jpg) = full_img.encode_jpeg(68)
                            && let Ok(Some(box_res)) = sys1.locate_box(target_hint, &full_jpg).await
                        {
                            if let Some(reason) = self.check_abort() {
                                self.restore_badge(&default_badge);
                                self.handle_abort(reason, my_seq);
                                return;
                            }
                            let bounds = full_img.bounds();
                            let (nx, ny) = box_res.center_norm();
                            let sx = bounds.left + (nx * bounds.width as f64).round() as i32;
                            let sy = bounds.top + (ny * bounds.height as f64).round() as i32;
                            let before = tokio::task::spawn_blocking(move || {
                                capture_luma_thumb(win_rect)
                            })
                            .await
                            .ok()
                            .and_then(|r| r.ok());
                            let jev_t0 = Instant::now();
                            let _ = tokio::task::spawn_blocking(move || click_at(sx, sy)).await;
                            let (changed, diff_ms) = if let Some(b) = before {
                                tokio::task::spawn_blocking(move || {
                                    let (ch, _, ms) = wait_for_visual_change(&b, 420, 30);
                                    (ch, ms)
                                })
                                .await
                                .unwrap_or((false, 0))
                            } else {
                                (true, 0)
                            };
                            let jev_ms = jev_t0.elapsed().as_millis() as u64;
                            if changed {
                                self.state.push_step(
                                    "Jev Box",
                                    format!(
                                        "Located & clicked ({sx},{sy}) · {:.0}% ({diff_ms}ms)",
                                        box_res.present_prob * 100.0
                                    ),
                                    jev_ms,
                                );
                                last_no_effect = None;
                                last_feedback = format!(
                                    "Jev Box clicked `{target_hint}` at ({sx},{sy}) -> visual change ({diff_ms}ms)."
                                );
                                continue;
                            }
                            self.state.push_step(
                                "Jev Box",
                                format!("({sx},{sy}) unchanged; zooming 4x4 SoM"),
                                jev_ms,
                            );
                        }

                        let som_img = draw_som_grid_crop(&full_img, mx, my, 420);
                        som_crop_bounds = Some(som_img.bounds());
                        som_img.encode_jpeg(70).unwrap_or_default()
                    } else {
                        full_img.encode_jpeg(jpeg_q).unwrap_or_default()
                    };

                    if !jpeg_bytes.is_empty() {
                        self.acp_budget.lock().1 += 1;
                        jpeg_b64_opt =
                            Some(base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes));
                    }
                }
            }

            // 3. Build rich, compact, unfiltered turn prompt (`ACTIVE DIRECTIVES`, `DesktopBrain`
            //    Profile/Playbook/RAG, `RECENT SESSION`, `OPEN WINDOWS`, `TABS`, full `DOM`).
            let active_directives = self.directives.lock().clone();
            let active_app_name = uia_snap
                .as_ref()
                .map(|s| s.process_name.as_str())
                .unwrap_or(&fg_process_key);
            let brain_block = self
                .brain
                .lock()
                .format_prompt_block(active_app_name, &brain_recalled);
            let turn_prompt = build_turn_prompt(
                &trimmed,
                redirected_from.as_deref(),
                active_mission_ctx.as_deref(),
                turn_cfg.voice_language.reply_language_name(),
                mode,
                &active_directives,
                &brain_block,
                &persistent_memory_block,
                &recent_history_snapshot,
                &open_windows,
                uia_snap.as_ref(),
                user_cursor_pos,
                target_elevated,
                attached_rect,
                attached_res_label.as_deref(),
                som_crop_bounds,
                masked_count,
                sys1.jev.is_some(),
                &last_feedback,
            );

            let mut exec_ctx = TurnExecContext {
                win_rect,
                uia_snap: uia_snap.clone(),
                target_hwnd: active_target_hwnd,
                shield_on,
                sys1: sys1.clone(),
                focus_restored: false,
                did_mutate_desktop: false,
                did_non_setup_action: false,
                did_verified_visual_change: false,
                executed_action_count: 0,
                feedback_lines: Vec::new(),
                last_no_effect: None,
                requested_screenshot: None,
                needs_visual_verify: false,
                pre_llm_at: Instant::now(),
                pre_llm_fg: current_non_self_foreground_hwnd(),
                pre_llm_thumb: capture_luma_thumb(win_rect).ok(),
                stale_checked: false,
                approved_destructive: bypass_destructive_gate,
            };

            // Smart Adaptive Effort: when user picks `Off`, keep Turn 1 at `Off` (avoiding extra
            // ACP `session/set_config_option` ping-pong RPCs!), and only auto-bump to `Low` on
            // genuinely deep multi-step goals or Turn >= 2 recovery.
            if turn_cfg.model_effort == ModelEffort::Off && (deep_goal || turn >= 2) {
                turn_cfg.model_effort = ModelEffort::Low;
            }

            let t_llm = Instant::now();
            let enable_stream_exec =
                mode == ActionMode::Act && AcpClient::supports_acp(turn_cfg.provider);

            let (raw_reply, streamed_steps_ran, deferred_done, deferred_await_user) =
                if enable_stream_exec {
                    self.run_streaming_acp_turn(
                        &turn_cfg,
                        &turn_prompt,
                        jpeg_b64_opt.as_deref(),
                        &root_goal,
                        &mut exec_ctx,
                    )
                    .await
                } else if let Some(tier) = direct_api_tier {
                    let sys_prompt = if use_fast_lite_prompt {
                        FAST_LITE_SYSTEM_PROMPT
                    } else {
                        CORE_SYSTEM_PROMPT
                    };
                    // ALWAYS attach the live Privacy-Shielded screenshot to Direct API calls
                    // (including `gemini-3.5-flash-lite`!) so it sees hidden menus/popups/layouts.
                    let img_for_call = jpeg_b64_opt.as_deref();
                    let pooled_res = tokio::select! {
                        r = self.engine.try_direct_gemini_tier(
                            &orig_turn_cfg,
                            tier,
                            sys_prompt,
                            &turn_prompt,
                            img_for_call,
                        ) => r,
                        reason = self.wait_for_abort() => {
                            self.engine.reset_session().await;
                            self.approved_risk_apps.lock().clear();
                            *self.acp_budget.lock() = (0, 0);
                            *self.in_progress_goal.lock() = None;
                            *self.waiting_user_task.lock() = None;
                            emit_annotation(None, true);
                            self.restore_badge(&default_badge);
                            self.handle_abort(reason, my_seq);
                            return;
                        }
                    };
                    self.sync_api_quota_state();

                    let res = match pooled_res {
                        Ok(Some((txt, actual_model))) => {
                            let is_real_action = matches!(
                                parse_agent_plan(&txt),
                                Ok(AgentPlan::Actions { ref steps, .. }) if !steps.is_empty()
                            );
                            if is_real_action || !use_fast_lite_prompt {
                                used_providers.clear();
                                used_providers.push(format!("Gemini API · {actual_model}"));
                                Ok(txt)
                            } else {
                                fast_visual_lane_active = false;
                                self.state.push_step(
                                    "Pool Escalate",
                                    format!("{actual_model} returned 0-step text — escalating to Antigravity"),
                                    0,
                                );
                                let mut fb_cfg = orig_turn_cfg.clone();
                                if fb_cfg.model_effort == ModelEffort::Off
                                    && (deep_goal || turn >= 2)
                                {
                                    fb_cfg.model_effort = ModelEffort::Low;
                                }
                                used_providers.clear();
                                used_providers.push(format!(
                                    "{} · {}",
                                    fb_cfg.provider.display_name(),
                                    fb_cfg.effective_model()
                                ));
                                self.engine
                                    .prompt_turn(
                                        &fb_cfg,
                                        CORE_SYSTEM_PROMPT,
                                        &turn_prompt,
                                        jpeg_b64_opt.as_deref(),
                                        false,
                                    )
                                    .await
                            }
                        }
                        Ok(None) => {
                            // 0ms pre-flight skip: all Direct API keys/slots for this tier are
                            // exhausted or cooling -> go straight to Antigravity ACP!
                            self.state.push_step(
                                "Quota Skip (0ms)",
                                "Direct API pool exhausted/cooling — routed straight to Antigravity",
                                0,
                            );
                            let mut fb_cfg = orig_turn_cfg.clone();
                            if fb_cfg.model_effort == ModelEffort::Off && (deep_goal || turn >= 2) {
                                fb_cfg.model_effort = ModelEffort::Low;
                            }
                            used_providers.clear();
                            used_providers.push(format!(
                                "{} · {}",
                                fb_cfg.provider.display_name(),
                                fb_cfg.effective_model()
                            ));
                            self.engine
                                .prompt_turn(
                                    &fb_cfg,
                                    CORE_SYSTEM_PROMPT,
                                    &turn_prompt,
                                    jpeg_b64_opt.as_deref(),
                                    false,
                                )
                                .await
                        }
                        Err(err) => {
                            self.state.push_step(
                                "Pool Fallback",
                                format!(
                                    "Direct API error ({}) — switched to Antigravity",
                                    truncate_text(&format!("{err:#}"), 48)
                                ),
                                0,
                            );
                            let mut fb_cfg = orig_turn_cfg.clone();
                            if fb_cfg.model_effort == ModelEffort::Off && (deep_goal || turn >= 2) {
                                fb_cfg.model_effort = ModelEffort::Low;
                            }
                            used_providers.clear();
                            used_providers.push(format!(
                                "{} · {}",
                                fb_cfg.provider.display_name(),
                                fb_cfg.effective_model()
                            ));
                            self.engine
                                .prompt_turn(
                                    &fb_cfg,
                                    CORE_SYSTEM_PROMPT,
                                    &turn_prompt,
                                    jpeg_b64_opt.as_deref(),
                                    false,
                                )
                                .await
                        }
                    };
                    (res, 0usize, None, None)
                } else {
                    let res = tokio::select! {
                        r = self.engine.prompt_turn(
                            &turn_cfg,
                            CORE_SYSTEM_PROMPT,
                            &turn_prompt,
                            jpeg_b64_opt.as_deref(),
                            false,
                        ) => r,
                        reason = self.wait_for_abort() => {
                            self.engine.reset_session().await;
                            self.approved_risk_apps.lock().clear();
                            *self.acp_budget.lock() = (0, 0);
                            *self.in_progress_goal.lock() = None;
                            *self.waiting_user_task.lock() = None;
                            emit_annotation(None, true);
                            self.restore_badge(&default_badge);
                            self.handle_abort(reason, my_seq);
                            return;
                        }
                    };
                    self.sync_api_quota_state();
                    (res, 0usize, None, None)
                };
            let llm_ms = t_llm.elapsed().as_millis() as u64;

            if let Some(reason) = self.check_abort() {
                self.restore_badge(&default_badge);
                self.handle_abort(reason, my_seq);
                return;
            }

            if streamed_steps_ran > 0 {
                if exec_ctx.did_mutate_desktop {
                    any_desktop_mutation = true;
                }
                if exec_ctx.target_hwnd != 0 && exec_ctx.target_hwnd != active_target_hwnd {
                    active_target_hwnd = exec_ctx.target_hwnd;
                    self.state.update(|s| s.target_hwnd = active_target_hwnd);
                }
                if let Some(question) = deferred_await_user {
                    self.finish_awaiting_user(question, &default_badge, my_seq);
                    return;
                }
                if let Some(done_summary) = deferred_done
                    && !exec_ctx.needs_visual_verify
                    && exec_ctx.last_no_effect.is_none()
                    && exec_ctx.requested_screenshot.is_none()
                    && self.pending_steering.lock().is_empty()
                {
                    if turn == 1 && deep_goal && !exec_ctx.did_non_setup_action {
                        last_no_effect = None;
                        requested_screenshot = Some((Some("360p".into()), None, false));
                        last_feedback = format!(
                            "{}\nDEEP EXECUTION GUARD: You only opened/focused the page or app. Do NOT stop yet — inspect the actual content/results, open 2-3 promising items in separate tabs or perform real interactive actions to genuinely complete the user's goal!",
                            exec_ctx.feedback_lines.join("\n")
                        );
                        continue;
                    }
                    if should_run_dec2_verify(&exec_ctx, deep_goal)
                        && let Some(override_feedback) = self
                            .run_dec2_post_verify(&trimmed, &sys1, shield_on, active_target_hwnd)
                            .await
                    {
                        last_no_effect = None;
                        requested_screenshot = Some((Some("360p".into()), None, false));
                        last_feedback = format!(
                            "{}\n{override_feedback}",
                            exec_ctx.feedback_lines.join("\n")
                        );
                        continue;
                    }
                    self.finish_done(
                        done_summary,
                        goal_t0,
                        &default_badge,
                        my_seq,
                        any_desktop_mutation,
                        format_used_providers(&used_providers),
                        &root_goal,
                    );
                    return;
                }
                last_no_effect = exec_ctx.last_no_effect;
                requested_screenshot = exec_ctx.requested_screenshot.or_else(|| {
                    exec_ctx
                        .needs_visual_verify
                        .then(|| (Some("360p".into()), None, false))
                });
                last_feedback = exec_ctx.feedback_lines.join("\n");
                continue;
            }

            let reply_text = match raw_reply {
                Ok(txt) => txt,
                Err(err) => {
                    let msg = format!("{err:#}");
                    self.restore_badge(&default_badge);
                    self.clear_in_progress(my_seq);
                    self.state
                        .push_step(format!("{turn_provider_name} Error"), msg.clone(), llm_ms);
                    self.state.update(|s| {
                        s.phase = IslandPhase::Answer;
                        s.status_line = format!("{turn_provider_name} Failed");
                        s.last_error = Some(msg.clone());
                        s.answer_text = format!("{turn_provider_name} error: {msg}");
                    });
                    self.schedule_auto_collapse(my_seq, Duration::from_secs(7));
                    return;
                }
            };

            let plan = match parse_agent_plan(&reply_text) {
                Ok(p) => p,
                Err(parse_err) => {
                    let clean = reply_text.trim();
                    if !clean.is_empty() && !clean.contains('{') {
                        self.finish_done(
                            clean.to_string(),
                            goal_t0,
                            &default_badge,
                            my_seq,
                            any_desktop_mutation,
                            format_used_providers(&used_providers),
                            &root_goal,
                        );
                        return;
                    }
                    last_feedback = format!(
                        "Your previous output was not valid JSON ({parse_err}). Reply ONLY with one raw JSON object."
                    );
                    continue;
                }
            };

            match plan {
                AgentPlan::Done { summary } => {
                    self.finish_done(
                        summary,
                        goal_t0,
                        &default_badge,
                        my_seq,
                        any_desktop_mutation,
                        format_used_providers(&used_providers),
                        &root_goal,
                    );
                    return;
                }
                AgentPlan::Actions { thought, steps } => {
                    if !thought.is_empty() {
                        last_thought = thought.clone();
                        self.state.update(|s| {
                            s.status_line = truncate_text(&thought, 60);
                        });
                    }

                    if mode != ActionMode::Act {
                        let preview = steps
                            .iter()
                            .map(|s| format!("{s:?}"))
                            .collect::<Vec<_>>()
                            .join(" → ");
                        let msg = format!(
                            "{} Mode (mouse untouched): {}",
                            mode.label(),
                            if thought.is_empty() {
                                preview
                            } else {
                                format!("{thought} [{preview}]")
                            }
                        );
                        self.finish_done(
                            msg,
                            goal_t0,
                            &default_badge,
                            my_seq,
                            false,
                            format_used_providers(&used_providers),
                            &root_goal,
                        );
                        return;
                    }

                    let mut batch_done: Option<String> = None;
                    let mut batch_await_user: Option<String> = None;
                    for step in steps {
                        match self
                            .execute_single_step(step, &root_goal, &thought, &mut exec_ctx)
                            .await
                        {
                            StepOutcome::Continue => {}
                            StepOutcome::Done(summary) => {
                                batch_done = Some(summary);
                                break;
                            }
                            StepOutcome::AwaitUser(question) => {
                                batch_await_user = Some(question);
                                break;
                            }
                            StepOutcome::StopBatch => break,
                            StepOutcome::Abort(reason) => {
                                self.restore_badge(&default_badge);
                                self.handle_abort(reason, my_seq);
                                return;
                            }
                        }
                    }

                    if exec_ctx.did_mutate_desktop {
                        any_desktop_mutation = true;
                    }

                    if exec_ctx.target_hwnd != 0 && exec_ctx.target_hwnd != active_target_hwnd {
                        active_target_hwnd = exec_ctx.target_hwnd;
                        self.state.update(|s| s.target_hwnd = active_target_hwnd);
                    }

                    if let Some(question) = batch_await_user {
                        self.finish_awaiting_user(question, &default_badge, my_seq);
                        return;
                    }

                    if let Some(summary) = batch_done
                        && !exec_ctx.needs_visual_verify
                        && exec_ctx.last_no_effect.is_none()
                        && self.pending_steering.lock().is_empty()
                    {
                        if turn == 1 && deep_goal && !exec_ctx.did_non_setup_action {
                            last_no_effect = None;
                            requested_screenshot = Some((Some("360p".into()), None, false));
                            last_feedback = format!(
                                "{}\nDEEP EXECUTION GUARD: You only opened/focused the page or app. Do NOT stop yet — inspect the actual content/results, open 2-3 promising items in separate tabs or perform real interactive actions to genuinely complete the user's goal!",
                                exec_ctx.feedback_lines.join("\n")
                            );
                            continue;
                        }
                        if should_run_dec2_verify(&exec_ctx, deep_goal)
                            && let Some(override_feedback) = self
                                .run_dec2_post_verify(&trimmed, &sys1, shield_on, active_target_hwnd)
                                .await
                        {
                            last_no_effect = None;
                            requested_screenshot = Some((Some("360p".into()), None, false));
                            last_feedback = format!(
                                "{}\n{override_feedback}",
                                exec_ctx.feedback_lines.join("\n")
                            );
                            continue;
                        }
                        self.finish_done(
                            summary,
                            goal_t0,
                            &default_badge,
                            my_seq,
                            any_desktop_mutation,
                            format_used_providers(&used_providers),
                            &root_goal,
                        );
                        return;
                    }

                    if exec_ctx.last_no_effect.is_some() {
                        consecutive_stalls = consecutive_stalls.saturating_add(1);
                    } else if exec_ctx.did_verified_visual_change {
                        consecutive_stalls = 0;
                    }
                    last_no_effect = exec_ctx.last_no_effect;
                    requested_screenshot = exec_ctx.requested_screenshot.or_else(|| {
                        exec_ctx
                            .needs_visual_verify
                            .then(|| (Some("360p".into()), None, false))
                    });
                    last_feedback = exec_ctx.feedback_lines.join("\n");
                }
            }
        }

        let summary = if last_thought.is_empty() {
            format!("Stopped after reaching step limit for \"{}\".", trimmed)
        } else {
            format!("Reached step limit. Last status: {last_thought}")
        };
        self.finish_done(
            summary,
            goal_t0,
            &default_badge,
            my_seq,
            any_desktop_mutation,
            format_used_providers(&used_providers),
            &root_goal,
        );
    }

    /// General multimodal `gemini-decision-2` post-action screen sensor (~200ms, 0 output tokens).
    /// Returns `Some(feedback)` ONLY if the screen clearly contradicts completion (e.g. unexpected
    /// error dialog, blocking overlay, or wrong screen), letting the AI model handle it autonomously!
    async fn run_dec2_post_verify(
        &self,
        goal: &str,
        sys1: &SystemOneEngine,
        shield_on: bool,
        fallback_hwnd: isize,
    ) -> Option<String> {
        sys1.gemini.as_ref()?;

        self.state.update(|s| {
            s.status_line = "Verifying…".into();
        });

        // Brief settle so newly opened windows/tabs paint their first frame.
        if self.sleep_interruptible(Duration::from_millis(160)).await.is_some() {
            return None;
        }

        let rect = foreground_window_rect()
            .map(|(_, r)| r)
            .or_else(|| window_rect_for_hwnd(fallback_hwnd))
            .unwrap_or_else(primary_screen_rect);

        let jpg_res = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let mut img = capture_region_rgb(rect, 342, 192)?;
            if shield_on {
                let sensitive = enumerate_sensitive_window_rects();
                let _ = redact_rects_in_image(&mut img, &sensitive);
            }
            img.encode_jpeg(55)
        })
        .await;

        let Ok(Ok(jpg)) = jpg_res else {
            return None;
        };

        let t0 = Instant::now();
        let check = match tokio::time::timeout(
            Duration::from_millis(1600),
            sys1.verify_screen(goal, &jpg),
        )
        .await
        {
            Ok(Ok(Some(c))) => c,
            _ => return None,
        };
        let ms = t0.elapsed().as_millis() as u64;

        if check.still_loading_prob >= 0.72 {
            self.state.push_step(
                "DEC-2 Verify",
                format!(
                    "Page loading ({:.0}%) — waiting briefly",
                    check.still_loading_prob * 100.0
                ),
                ms,
            );
            let _ = self.sleep_interruptible(Duration::from_millis(650)).await;
            return None;
        }

        if check.blocking_popup_prob >= 0.72 {
            self.state.push_step(
                "DEC-2 Verify",
                format!(
                    "Blocking dialog/overlay detected ({:.0}%) — returning to planner",
                    check.blocking_popup_prob * 100.0
                ),
                ms,
            );
            return Some(format!(
                "DEC-2 visual sensor detected a blocking popup/dialog/overlay ({:.0}%). Inspect the attached 360p screenshot and fresh UIA DOM, handle it, and complete the goal.",
                check.blocking_popup_prob * 100.0
            ));
        }

        if check.goal_succeeded_prob < 0.42 {
            self.state.push_step(
                "DEC-2 Verify",
                format!(
                    "Not yet complete ({:.0}%) — continuing",
                    check.goal_succeeded_prob * 100.0
                ),
                ms,
            );
            return Some(format!(
                "DEC-2 visual sensor indicates the goal is not yet visibly completed ({:.0}%). Inspect the attached 360p screenshot and fresh DOM to finish accurately.",
                check.goal_succeeded_prob * 100.0
            ));
        }

        self.state.push_step(
            "DEC-2 Verify",
            format!("Confirmed ({:.0}%)", check.goal_succeeded_prob * 100.0),
            ms,
        );
        None
    }

    async fn run_streaming_acp_turn(
        &self,
        turn_cfg: &JarvisConfig,
        turn_prompt: &str,
        jpeg_b64: Option<&str>,
        goal_hint: &str,
        ctx: &mut TurnExecContext,
    ) -> (Result<String>, usize, Option<String>, Option<String>) {
        let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<String>();
        let engine = self.engine.clone();
        let cfg_owned = turn_cfg.clone();
        let prompt_owned = turn_prompt.to_string();
        let img_owned = jpeg_b64.map(|s| s.to_string());

        let mut rpc_handle = tokio::spawn(async move {
            engine
                .prompt_turn_streaming(
                    &cfg_owned,
                    CORE_SYSTEM_PROMPT,
                    &prompt_owned,
                    img_owned.as_deref(),
                    false,
                    Some(chunk_tx),
                )
                .await
        });

        let mut scanner = StreamingStepScanner::new();
        let mut streamed_ran = 0usize;
        let mut deferred_done: Option<String> = None;
        let mut deferred_await_user: Option<String> = None;
        let mut batch_stopped = false;
        let mut rpc_result: Option<Result<String>> = None;

        loop {
            tokio::select! {
                biased;
                _ = self.wait_for_abort() => {
                    rpc_handle.abort();
                    self.engine.reset_session().await;
                    self.approved_risk_apps.lock().clear();
                    *self.acp_budget.lock() = (0, 0);
                    *self.in_progress_goal.lock() = None;
                    *self.waiting_user_task.lock() = None;
                    emit_annotation(None, true);
                    return (Err(anyhow::anyhow!("Aborted")), streamed_ran, None, None);
                }
                maybe_chunk = chunk_rx.recv() => {
                    match maybe_chunk {
                        Some(chunk) => {
                            if batch_stopped {
                                continue;
                            }
                            let steps = scanner.push_chunk(&chunk);
                            for step in steps {
                                if let AgentStep::Done { summary } = step {
                                    deferred_done = Some(summary);
                                    batch_stopped = true;
                                    break;
                                }
                                // Never run `Animate` mid-stream while `rpc_handle` still holds
                                // `self.acp.lock()` — defer it so the outer ACP turn releases the
                                // lock cleanly first (eliminates 18s/36s re-entrant contention!).
                                if matches!(step, AgentStep::Animate { .. }) && streamed_ran == 0 {
                                    batch_stopped = true;
                                    break;
                                }
                                streamed_ran += 1;
                                match self.execute_single_step(step, goal_hint, "", ctx).await {
                                    StepOutcome::Continue => {}
                                    StepOutcome::Done(summary) => {
                                        deferred_done = Some(summary);
                                        batch_stopped = true;
                                        break;
                                    }
                                    StepOutcome::AwaitUser(question) => {
                                        deferred_await_user = Some(question);
                                        batch_stopped = true;
                                        break;
                                    }
                                    StepOutcome::StopBatch => {
                                        batch_stopped = true;
                                        break;
                                    }
                                    StepOutcome::Abort(_) => {
                                        rpc_handle.abort();
                                        self.engine.reset_session().await;
                                        self.approved_risk_apps.lock().clear();
                                        *self.acp_budget.lock() = (0, 0);
                                        *self.in_progress_goal.lock() = None;
                                        *self.waiting_user_task.lock() = None;
                                        emit_annotation(None, true);
                                        return (Err(anyhow::anyhow!("Aborted")), streamed_ran, None, None);
                                    }
                                }
                            }
                        }
                        None => {
                            if rpc_result.is_none() {
                                rpc_result = Some(match rpc_handle.await {
                                    Ok(r) => r,
                                    Err(e) => Err(anyhow::anyhow!("ACP turn task error: {e}")),
                                });
                            }
                            break;
                        }
                    }
                }
                join_res = &mut rpc_handle, if rpc_result.is_none() => {
                    rpc_result = Some(match join_res {
                        Ok(r) => r,
                        Err(e) => Err(anyhow::anyhow!("ACP turn task error: {e}")),
                    });
                    while let Ok(chunk) = chunk_rx.try_recv() {
                        if batch_stopped {
                            continue;
                        }
                        for step in scanner.push_chunk(&chunk) {
                            if let AgentStep::Done { summary } = step {
                                deferred_done = Some(summary);
                                batch_stopped = true;
                                break;
                            }
                            streamed_ran += 1;
                            match self.execute_single_step(step, goal_hint, "", ctx).await {
                                StepOutcome::Continue => {}
                                StepOutcome::Done(summary) => {
                                    deferred_done = Some(summary);
                                    batch_stopped = true;
                                    break;
                                }
                                StepOutcome::AwaitUser(question) => {
                                    deferred_await_user = Some(question);
                                    batch_stopped = true;
                                    break;
                                }
                                StepOutcome::StopBatch => {
                                    batch_stopped = true;
                                    break;
                                }
                                StepOutcome::Abort(_) => {
                                    return (Err(anyhow::anyhow!("Aborted")), streamed_ran, None, None);
                                }
                            }
                        }
                    }
                    break;
                }
            }
        }

        let final_res =
            rpc_result.unwrap_or_else(|| Err(anyhow::anyhow!("ACP turn ended without response")));
        (final_res, streamed_ran, deferred_done, deferred_await_user)
    }

    /// Resolves a UIA element by `name` locally first, then falls back cleanly to general
    /// `gemini-decision-2` semantic `select_ui_candidate` (~180ms, 0 output tokens) if wording differs.
    async fn resolve_name_with_dec2(
        &self,
        name: &str,
        ctx: &TurnExecContext,
    ) -> Result<(i32, i32, String)> {
        if let Ok(hit) = resolve_click_name(ctx.uia_snap.as_ref(), name) {
            return Ok(hit);
        }

        if let Some(snap) = ctx.uia_snap.as_ref()
            && ctx.sys1.gemini.is_some()
        {
            let candidates: Vec<(String, String)> = snap
                .elements
                .iter()
                .filter(|e| e.is_enabled && !e.is_password && !e.name.is_empty())
                .take(28)
                .map(|e| (e.id.clone(), format!("{}: {}", e.role, e.name)))
                .collect();

            if !candidates.is_empty() {
                let t0 = Instant::now();
                if let Ok(Ok(Some((best_id, prob)))) = tokio::time::timeout(
                    Duration::from_millis(1200),
                    ctx.sys1.select_ui_candidate(name, &candidates),
                )
                .await
                    && let Ok((cx, cy, label)) = resolve_click_id(Some(snap), &best_id)
                {
                    let ms = t0.elapsed().as_millis() as u64;
                    self.state.push_step(
                        "DEC-2 UI Pick",
                        format!("Matched \"{name}\" → {label} ({:.0}%)", prob * 100.0),
                        ms,
                    );
                    return Ok((cx, cy, label));
                }
            }
        }

        Err(anyhow::anyhow!(
            "No UIA element matching `{name}` found in target window"
        ))
    }

    async fn execute_single_step(
        &self,
        step: AgentStep,
        goal_hint: &str,
        thought: &str,
        ctx: &mut TurnExecContext,
    ) -> StepOutcome {
        if let Some(reason) = self.check_abort() {
            if reason == AbortReason::UserYield && self.wait_out_user_pause().await {
                // Human let go — execute the step cleanly!
            } else {
                return StepOutcome::Abort(reason);
            }
        }
        // If the user just typed/spoke live steering while this batch is mid-flight, stop the
        // remaining stale steps cleanly so the very next turn applies the steering immediately!
        if !self.pending_steering.lock().is_empty() {
            return StepOutcome::StopBatch;
        }

        // Preserve the model's natural human-language `thought` in the Notch when present;
        // only fall back to dry technical step captions if no thought was provided.
        if thought.trim().is_empty() {
            let live_caption = step_status_caption(&step);
            self.state.update(|s| {
                s.status_line = live_caption;
            });
        }

        let needs_target_focus = matches!(
            step,
            AgentStep::Click { .. }
                | AgentStep::ClickId { .. }
                | AgentStep::ClickName { .. }
                | AgentStep::DoubleClick { .. }
                | AgentStep::RightClick { .. }
                | AgentStep::MiddleClick { .. }
                | AgentStep::Hover { .. }
                | AgentStep::HoldClick { .. }
                | AgentStep::HoldKey { .. }
                | AgentStep::LocateClick { .. }
                | AgentStep::LocateType { .. }
                | AgentStep::Drag { .. }
                | AgentStep::DragDrop { .. }
                | AgentStep::DrawStrokes { .. }
                | AgentStep::TypeText { .. }
                | AgentStep::ClipboardWrite { paste: true, .. }
                | AgentStep::Hotkey { .. }
                | AgentStep::Scroll { .. }
                | AgentStep::WatchRegion { .. }
                | AgentStep::ClickVisualTargets { .. }
        );
        if matches!(
            step,
            AgentStep::Click { .. }
                | AgentStep::ClickId { .. }
                | AgentStep::ClickName { .. }
                | AgentStep::DoubleClick { .. }
                | AgentStep::RightClick { .. }
                | AgentStep::MiddleClick { .. }
                | AgentStep::Hover { .. }
                | AgentStep::HoldClick { .. }
                | AgentStep::HoldKey { .. }
                | AgentStep::LocateClick { .. }
                | AgentStep::LocateType { .. }
                | AgentStep::Drag { .. }
                | AgentStep::DragDrop { .. }
                | AgentStep::DrawStrokes { .. }
                | AgentStep::TypeText { .. }
                | AgentStep::ClipboardWrite { .. }
                | AgentStep::Hotkey { .. }
                | AgentStep::Scroll { .. }
                | AgentStep::WatchRegion { .. }
                | AgentStep::ClickVisualTargets { .. }
                | AgentStep::WaitForTarget { .. }
                | AgentStep::RunDecisionLoop { .. }
                | AgentStep::WindowArrange { .. }
                | AgentStep::OcrScreen { .. }
                | AgentStep::RunShell { .. }
                | AgentStep::AnnotateScreen { .. }
                | AgentStep::Animate { .. }
                | AgentStep::ClearAnnotations
                | AgentStep::AskUser { .. }
                | AgentStep::SetDirective { .. }
                | AgentStep::ClearDirectives
                | AgentStep::Remember { .. }
                | AgentStep::LearnPlaybook { .. }
        ) {
            ctx.did_non_setup_action = true;
        }
        if !matches!(
            step,
            AgentStep::Wait { .. }
                | AgentStep::Screenshot { .. }
                | AgentStep::ListApps { .. }
                | AgentStep::Done { .. }
        ) {
            ctx.executed_action_count += 1;
        }
        if needs_target_focus && !ctx.focus_restored && ctx.target_hwnd != 0 {
            let hwnd = ctx.target_hwnd;
            let _ = tokio::task::spawn_blocking(move || restore_focus(hwnd)).await;
            ctx.focus_restored = true;
            if let Some(reason) = self.sleep_interruptible(Duration::from_millis(40)).await {
                return StepOutcome::Abort(reason);
            }
        }

        // Benson-style Scoped UserYield: arm human mouse/keyboard takeover detection ONLY
        // while physically manipulating the pointer or keyboard. Thinking, opening apps/URLs,
        // running shell scripts, answering questions, and drawing animations NEVER pause when
        // the user moves the mouse.
        let is_physical_input = matches!(
            step,
            AgentStep::Click { .. }
                | AgentStep::DoubleClick { .. }
                | AgentStep::RightClick { .. }
                | AgentStep::Drag { .. }
                | AgentStep::DragDrop { .. }
                | AgentStep::DrawStrokes { .. }
                | AgentStep::ClickId { .. }
                | AgentStep::ClickName { .. }
                | AgentStep::HoldClick { .. }
                | AgentStep::HoldKey { .. }
                | AgentStep::LocateClick { .. }
                | AgentStep::TypeText { .. }
                | AgentStep::LocateType { .. }
                | AgentStep::Hotkey { .. }
                | AgentStep::Scroll { .. }
                | AgentStep::ClickVisualTargets { .. }
        );

        // Stale-Screen Guard (fixes Monkeytype "timer ended -> results screen appeared while LLM
        // was thinking -> blindly typed into results"): before the FIRST physical input step of a
        // turn that took >= 1.4s to think, do a 1ms check for major screen/window transitions.
        if is_physical_input && !ctx.stale_checked && ctx.executed_action_count <= 1 {
            ctx.stale_checked = true;
            if ctx.pre_llm_at.elapsed() >= Duration::from_millis(1400) {
                let post_fg = current_non_self_foreground_hwnd();
                let fg_switched =
                    ctx.pre_llm_fg.is_some() && post_fg.is_some() && ctx.pre_llm_fg != post_fg;
                let big_screen_shift = if let Some(ref pre) = ctx.pre_llm_thumb {
                    let wr = ctx.win_rect;
                    tokio::task::spawn_blocking(move || capture_luma_thumb(wr).ok())
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|post| {
                            let d = compare_thumbs(pre, &post);
                            d.changed_tiles >= 22 || d.global_mad >= 18.0
                        })
                } else {
                    false
                };
                if fg_switched || big_screen_shift {
                    self.state.push_step(
                        "Stale Screen",
                        "Screen changed while thinking — re-observing",
                        0,
                    );
                    ctx.requested_screenshot = Some((Some("360p".into()), None, false));
                    ctx.feedback_lines.push(
                        "STALE SCREEN GUARD: The screen changed dramatically while you were thinking (e.g. timer ended, results/popup appeared, or window switched). Skipped stale input — inspect the fresh screen before acting!".into(),
                    );
                    return StepOutcome::StopBatch;
                }
            }
        }

        let _acting_guard = if is_physical_input {
            self.user_yield
                .as_deref()
                .map(UserYieldMonitor::begin_agent_acting)
        } else {
            None
        };

        match step {
            AgentStep::Done { summary } => StepOutcome::Done(summary),
            AgentStep::Screenshot {
                resolution,
                region,
                grid,
            } => {
                let res_label = resolution.clone().unwrap_or_else(|| "360p".into());
                ctx.requested_screenshot = Some((resolution, region, grid));
                self.state.push_step(
                    "Screenshot",
                    if grid {
                        format!("Capturing {res_label} frame + coord grid")
                    } else {
                        format!("Capturing {res_label} frame")
                    },
                    0,
                );
                ctx.feedback_lines
                    .push(format!("Captured {res_label} screenshot for inspection."));
                StepOutcome::StopBatch
            }
            AgentStep::OcrScreen { region } => {
                let step_t0 = Instant::now();
                let cap_rect = region
                    .map(|[x, y, w, h]| ScreenRect::new(x, y, w.max(16), h.max(16)))
                    .or_else(|| foreground_window_rect().map(|(_, r)| r))
                    .unwrap_or(ctx.win_rect);
                let shield = ctx.shield_on;
                let ocr_res = tokio::task::spawn_blocking(move || -> Result<Vec<_>> {
                    let mut img = capture_region_rgb(cap_rect, 1280, 720)?;
                    if shield {
                        let sensitive = enumerate_sensitive_window_rects();
                        let _ = redact_rects_in_image(&mut img, &sensitive);
                    }
                    ocr_captured_image(&img, 45)
                })
                .await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match ocr_res {
                    Ok(Ok(items)) => {
                        let count = items.len();
                        let compact = format_compact_ocr(&items, 1800);
                        self.state.push_step(
                            "Offline OCR",
                            format!("Read {count} text line(s)"),
                            elapsed,
                        );
                        if compact.is_empty() {
                            ctx.feedback_lines.push("Offline OCR found no visible text.".into());
                        } else {
                            ctx.feedback_lines.push(format!(
                                "OFFLINE OCR ({count} lines, screen centers):\n{compact}"
                            ));
                        }
                    }
                    Ok(Err(e)) => {
                        let m = format!("Offline OCR unavailable: {e:#}");
                        self.state.push_step("OCR Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                    }
                    Err(e) => {
                        ctx.feedback_lines.push(format!("OCR join error: {e}"));
                    }
                }
                StepOutcome::StopBatch
            }
            AgentStep::RunShell {
                command,
                timeout_ms,
            } => {
                if !ctx.approved_destructive
                    && let Some(shell_risk) = assess_shell_risk(&command)
                {
                    let pct = (shell_risk.prob * 100.0).round();
                    self.state.push_step(
                        "Send / Confirm",
                        format!("Blocked risky shell ({pct:.0}%): {}", truncate_text(&command, 48)),
                        0,
                    );
                    let reason_msg = shell_risk.reason.clone();
                    self.state.update(|s| {
                        s.phase = IslandPhase::Answer;
                        s.status_line = format!("Confirm shell · {pct:.0}%");
                        s.pending_confirmation = Some(PendingConfirmation {
                            goal: format!("Execute PowerShell command: {command}"),
                            risk_prob: shell_risk.prob,
                            reason: reason_msg.clone(),
                        });
                        s.answer_text = reason_msg.clone();
                    });
                    return StepOutcome::AwaitUser(reason_msg);
                }
                let step_t0 = Instant::now();
                let cmd_c = command.clone();
                let res = tokio::task::spawn_blocking(move || {
                    execute_shell_command(&cmd_c, timeout_ms)
                })
                .await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                let mut shell_clean_done = false;
                match res {
                    Ok(Ok(output)) => {
                        if output.starts_with("(exit=0)") && output.contains("(no output)") {
                            shell_clean_done = true;
                            ctx.did_verified_visual_change = true;
                        }
                        self.state.push_step(
                            "Shell",
                            format!(
                                "{} → {}",
                                truncate_text(&command, 42),
                                truncate_text(&output, 80)
                            ),
                            elapsed,
                        );
                        ctx.feedback_lines
                            .push(format!("SHELL OUTPUT (`{}`):\n{output}", truncate_text(&command, 80)));
                    }
                    Ok(Err(e)) => {
                        let m = format!("Shell error: {e:#}");
                        self.state.push_step("Shell Blocked/Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                    }
                    Err(e) => {
                        ctx.feedback_lines.push(format!("Shell join error: {e}"));
                    }
                }
                if shell_clean_done {
                    StepOutcome::Continue
                } else {
                    StepOutcome::StopBatch
                }
            }
            AgentStep::Wait { ms } => {
                let clamped = ms.min(8_000);
                let step_t0 = Instant::now();
                if let Some(reason) = self
                    .sleep_interruptible(Duration::from_millis(clamped))
                    .await
                {
                    return StepOutcome::Abort(reason);
                }
                let elapsed = step_t0.elapsed().as_millis() as u64;
                self.state
                    .push_step("Wait", format!("{clamped}ms"), elapsed);
                ctx.feedback_lines.push(format!("Waited {clamped}ms."));
                StepOutcome::Continue
            }
            AgentStep::WaitForTarget {
                target,
                then,
                text,
                press_enter,
                timeout_ms,
            } => {
                let step_t0 = Instant::now();
                let timeout = Duration::from_millis(timeout_ms.clamp(500, 12_000));
                let then_norm = then.trim().to_ascii_lowercase();
                let mut poll_idx: u32 = 0;
                let mut skip_slow_uia = false;
                let mut last_jev_try: Option<Instant> = None;
                let mut matched: Option<(i32, i32, String, isize, Option<UiSnapshot>)> = None;

                while step_t0.elapsed() < timeout {
                    if let Some(reason) = self.check_abort() {
                        if reason == AbortReason::UserYield && self.wait_out_user_pause().await {
                            // Resumed cleanly after user idle.
                        } else {
                            return StepOutcome::Abort(reason);
                        }
                    }

                    let fg = current_non_self_foreground_hwnd().unwrap_or(ctx.target_hwnd);
                    // Cap UIA polling to 350ms so slow WebView2/Electron trees (e.g. WhatsApp 2.8s/poll)
                    // never stall WaitForTarget — fall straight through to Jev Box (~400ms)!
                    let snap_opt = if skip_slow_uia {
                        None
                    } else {
                        match tokio::time::timeout(
                            Duration::from_millis(350),
                            tokio::task::spawn_blocking(move || {
                                capture_window_snapshot(fg, 160).ok()
                            }),
                        )
                        .await
                        {
                            Ok(Ok(s)) => s,
                            _ => {
                                skip_slow_uia = true;
                                None
                            }
                        }
                    };

                    if let Some(ref snap) = snap_opt {
                        if let Some(el) = find_element_by_name(snap, &target) {
                            let (cx, cy) = el.rect.center();
                            let label = format!("{} \"{}\"", el.role, el.name);
                            matched = Some((cx, cy, label, fg, snap_opt));
                            break;
                        }
                        if then_norm == "type"
                            && let Some(el) = find_generic_edit_fallback(snap, &target)
                        {
                            let (cx, cy) = el.rect.center();
                            let label = format!("{} \"{}\"", el.role, el.name);
                            matched = Some((cx, cy, label, fg, snap_opt));
                            break;
                        }
                    }

                    poll_idx += 1;
                    let can_try_jev = poll_idx >= 1
                        && ctx.sys1.jev.is_some()
                        && last_jev_try
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(450));

                    if can_try_jev {
                        last_jev_try = Some(Instant::now());
                        let rect = window_rect_for_hwnd(fg)
                            .or_else(|| foreground_window_rect().map(|(_, r)| r))
                            .unwrap_or(ctx.win_rect);
                        let shield = ctx.shield_on;
                        let cap = tokio::task::spawn_blocking(move || -> Result<_> {
                            let mut img = capture_region_rgb(rect, 854, 480)?;
                            if shield {
                                let sensitive = enumerate_sensitive_window_rects();
                                let _ = redact_rects_in_image(&mut img, &sensitive);
                            }
                            let bounds = img.bounds();
                            let jpg = img.encode_jpeg(66)?;
                            Ok((bounds, jpg))
                        })
                        .await;
                        if let Ok(Ok((bounds, jpg))) = cap
                            && let Ok(Ok(Some(box_res))) = tokio::time::timeout(
                                Duration::from_millis(1200),
                                ctx.sys1.locate_box(&target, &jpg),
                            )
                            .await
                            && box_res.present_prob >= 0.55
                        {
                            let (nx, ny) = box_res.center_norm();
                            let sx = bounds.left + (nx * bounds.width as f64).round() as i32;
                            let sy = bounds.top + (ny * bounds.height as f64).round() as i32;
                            let label = format!(
                                "Jev \"{target}\" ({:.0}%)",
                                box_res.present_prob * 100.0
                            );
                            matched = Some((sx, sy, label, fg, snap_opt));
                            break;
                        }
                    }

                    if let Some(reason) =
                        self.sleep_interruptible(Duration::from_millis(130)).await
                    {
                        return StepOutcome::Abort(reason);
                    }
                }

                let Some((cx, cy, label, fg, snap_opt)) = matched else {
                    let elapsed = step_t0.elapsed().as_millis() as u64;
                    self.state.push_step(
                        "WaitForTarget",
                        format!("Timed out waiting for \"{target}\" — attaching 360p screenshot"),
                        elapsed,
                    );
                    ctx.requested_screenshot = Some((Some("360p".into()), None, false));
                    ctx.feedback_lines.push(format!(
                        "Target `{target}` did not appear within {}ms; attached 360p screenshot for inspection.",
                        timeout.as_millis()
                    ));
                    return StepOutcome::StopBatch;
                };

                if fg != 0 {
                    ctx.target_hwnd = fg;
                    ctx.focus_restored = true;
                    if let Some(r) = window_rect_for_hwnd(fg) {
                        ctx.win_rect = r;
                    }
                }
                if let Some(s) = snap_opt {
                    ctx.uia_snap = Some(s);
                }

                let action_res: Result<String> = match then_norm.as_str() {
                    "wait" | "none" => Ok(format!("Appeared: {label} ({cx},{cy})")),
                    "double_click" => {
                        ctx.did_mutate_desktop = true;
                        tokio::task::spawn_blocking(move || double_click_at(cx, cy))
                            .await
                            .map_err(|e| anyhow::anyhow!("join error: {e}"))
                            .and_then(|r| r)
                            .map(|()| format!("Double-clicked {label} at ({cx},{cy})"))
                    }
                    "right_click" => {
                        ctx.did_mutate_desktop = true;
                        let r = tokio::task::spawn_blocking(move || right_click_at(cx, cy))
                            .await
                            .map_err(|e| anyhow::anyhow!("join error: {e}"))
                            .and_then(|r| r)
                            .map(|()| format!("Right-clicked {label} at ({cx},{cy})"));
                        let _ = self.sleep_interruptible(Duration::from_millis(120)).await;
                        r
                    }
                    "type" => {
                        ctx.did_mutate_desktop = true;
                        let payload = text.clone().unwrap_or_default();
                        tokio::task::spawn_blocking(move || -> Result<String> {
                            click_at(cx, cy)?;
                            std::thread::sleep(Duration::from_millis(150));
                            if !payload.is_empty() {
                                type_unicode(&payload)?;
                            }
                            if press_enter {
                                std::thread::sleep(Duration::from_millis(25));
                                let vks = parse_hotkey("enter")?;
                                send_combo(&vks)?;
                                Ok(format!(
                                    "Typed \"{}\" + Enter in {label}",
                                    truncate_text(&payload, 36)
                                ))
                            } else {
                                Ok(format!(
                                    "Typed \"{}\" in {label}",
                                    truncate_text(&payload, 36)
                                ))
                            }
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("join error: {e}"))
                        .and_then(|r| r)
                    }
                    _ => {
                        ctx.did_mutate_desktop = true;
                        tokio::task::spawn_blocking(move || -> Result<String> {
                            notify_virtual_click(cx, cy);
                            if try_invoke_element_at(cx, cy) {
                                Ok(format!("Invoked {label} at ({cx},{cy})"))
                            } else {
                                click_at(cx, cy)?;
                                Ok(format!("Clicked {label} at ({cx},{cy})"))
                            }
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!("join error: {e}"))
                        .and_then(|r| r)
                    }
                };

                let elapsed = step_t0.elapsed().as_millis() as u64;
                match action_res {
                    Ok(desc) => {
                        ctx.did_verified_visual_change = true;
                        self.state.push_step("WaitForTarget", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        if then_norm != "wait" && then_norm != "none" {
                            let _ = self.sleep_interruptible(Duration::from_millis(55)).await;
                        }
                        StepOutcome::Continue
                    }
                    Err(e) => {
                        let m = format!("WaitForTarget `{target}` action failed: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::RunDecisionLoop {
                mode,
                question,
                target,
                on_yes_key,
                region,
                timeout_ms,
                max_calls,
            } => {
                let mode_norm = mode.trim().to_ascii_lowercase();
                if mode_norm == "local_change" {
                    // Pure 0-ms local CPU reflex (~80 Hz, 0 API calls) — NEVER blocked by API call budget!
                    let eff_timeout = Duration::from_millis(timeout_ms.clamp(1_000, 30_000));
                    let cap_rect = region
                        .map(|[x, y, w, h]| ScreenRect::new(x, y, w.max(16), h.max(16)))
                        .or_else(|| foreground_window_rect().map(|(_, r)| r))
                        .unwrap_or(ctx.win_rect);
                    let wants_click = on_yes_key
                        .as_deref()
                        .is_some_and(|k| k.trim().eq_ignore_ascii_case("click"));
                    let key_vks: Option<Vec<u16>> = if wants_click {
                        None
                    } else {
                        on_yes_key
                            .as_deref()
                            .map(str::trim)
                            .filter(|k| !k.is_empty())
                            .and_then(|k| parse_hotkey(k).ok())
                            .or_else(|| parse_hotkey("space").ok())
                    };
                    let cancel_flag = Arc::clone(&self.task_cancel);
                    let yield_mon = self.user_yield.clone();

                    let loop_res = tokio::task::spawn_blocking(move || {
                        let loop_t0 = Instant::now();
                        // Brief settle so any opening keystroke/click finishes before sampling baseline.
                        std::thread::sleep(Duration::from_millis(40));
                        let mut baseline = capture_luma_thumb(cap_rect).ok();
                        let mut triggers: u32 = 0;
                        let mut frames: u32 = 0;
                        let mut last_fire: Option<Instant> = None;
                        let mut quiet_since = Instant::now();
                        let mut aborted = false;

                        while loop_t0.elapsed() < eff_timeout {
                            if cancel_flag.load(Ordering::Relaxed)
                                || yield_mon.as_ref().is_some_and(|y| y.is_yielded())
                            {
                                aborted = true;
                                break;
                            }
                            if let Ok(cur) = capture_luma_thumb(cap_rect) {
                                frames += 1;
                                if let Some(ref base) = baseline {
                                    let diff = compare_thumbs(base, &cur);
                                    let cooldown_ok = last_fire
                                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(280));
                                    let obstacle_hit =
                                        diff.changed_tiles > 0 || diff.global_mad >= 3.5;
                                    if obstacle_hit {
                                        quiet_since = Instant::now();
                                        if cooldown_ok {
                                            let fired = if let Some(ref vks) = key_vks {
                                                send_combo(vks).is_ok()
                                            } else {
                                                let cx = cap_rect.left + cap_rect.width / 2;
                                                let cy = cap_rect.top + cap_rect.height / 2;
                                                click_at(cx, cy).is_ok()
                                            };
                                            if fired {
                                                triggers += 1;
                                                last_fire = Some(Instant::now());
                                            }
                                        }
                                    } else if quiet_since.elapsed() >= Duration::from_millis(1200) {
                                        // Gently refresh baseline on quiet frames (adapts to day/night mode shifts!).
                                        baseline = Some(cur);
                                        quiet_since = Instant::now();
                                    }
                                } else {
                                    baseline = Some(cur);
                                }
                            }
                            std::thread::sleep(Duration::from_millis(11));
                        }

                        (triggers, frames, loop_t0.elapsed().as_millis() as u64, aborted)
                    })
                    .await;

                    if let Ok((triggers, frames, elapsed, aborted)) = loop_res {
                        if triggers > 0 {
                            ctx.did_mutate_desktop = true;
                            ctx.did_verified_visual_change = true;
                        }
                        let desc = format!(
                            "Local 0-ms reflex: {triggers} trigger(s) across {frames} frame(s) ({elapsed}ms, 0 API calls)"
                        );
                        self.state.push_step("Local Reflex", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        if aborted {
                            if let Some(reason) = self.check_abort() {
                                return StepOutcome::Abort(reason);
                            }
                        }
                    }
                    return StepOutcome::Continue;
                }

                let cfg_max_calls = self.cfg.lock().max_reflex_calls;
                if cfg_max_calls == 0 {
                    let msg = "Live semantic reflex loop is disabled (max_reflex_calls = 0 in Studio Safety & HUD).";
                    self.state.push_step("Reflex Guard", msg, 0);
                    ctx.feedback_lines.push(msg.into());
                    return StepOutcome::StopBatch;
                }

                let is_locate = mode_norm == "locate_click";
                if is_locate && (ctx.sys1.jev.is_none() || target.as_deref().unwrap_or("").trim().is_empty()) {
                    ctx.requested_screenshot = Some((Some("360p".into()), None, false));
                    ctx.feedback_lines.push(
                        "run_decision_loop(locate_click) requires TypeSafe Jev key and a non-empty target; attached 360p screenshot."
                            .into(),
                    );
                    return StepOutcome::StopBatch;
                }
                if !is_locate && (ctx.sys1.gemini.is_none() || question.as_deref().unwrap_or("").trim().is_empty()) {
                    ctx.requested_screenshot = Some((Some("360p".into()), None, false));
                    ctx.feedback_lines.push(
                        "run_decision_loop(yes_no) requires Gemini DEC-2 key and a non-empty question; attached 360p screenshot."
                            .into(),
                    );
                    return StepOutcome::StopBatch;
                }

                let eff_max = max_calls.max(1).min(cfg_max_calls);
                let eff_timeout = Duration::from_millis(timeout_ms.clamp(1_000, 30_000));
                let loop_t0 = Instant::now();
                let mut calls: u32 = 0;
                let mut triggers: u32 = 0;
                let q_text = question.unwrap_or_default();
                let t_text = target.unwrap_or_default();
                let key_vks: Option<Vec<u16>> = on_yes_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|k| !k.is_empty() && !k.eq_ignore_ascii_case("click"))
                    .and_then(|k| parse_hotkey(k).ok());

                while calls < eff_max && loop_t0.elapsed() < eff_timeout {
                    if let Some(reason) = self.check_abort() {
                        if reason == AbortReason::UserYield && self.wait_out_user_pause().await {
                            // Resumed cleanly after user idle.
                        } else {
                            return StepOutcome::Abort(reason);
                        }
                    }

                    let cap_rect = region
                        .map(|[x, y, w, h]| ScreenRect::new(x, y, w.max(16), h.max(16)))
                        .or_else(|| foreground_window_rect().map(|(_, r)| r))
                        .unwrap_or(ctx.win_rect);
                    let shield = ctx.shield_on;
                    let (mw, mh, q) = if is_locate { (640, 360, 65) } else { (480, 270, 58) };

                    let cap = tokio::task::spawn_blocking(move || -> Result<_> {
                        let mut img = capture_region_rgb(cap_rect, mw, mh)?;
                        if shield {
                            let sensitive = enumerate_sensitive_window_rects();
                            let _ = redact_rects_in_image(&mut img, &sensitive);
                        }
                        let bounds = img.bounds();
                        let jpg = img.encode_jpeg(q)?;
                        Ok((bounds, jpg))
                    })
                    .await;

                    let Ok(Ok((bounds, jpg))) = cap else {
                        break;
                    };

                    calls += 1;
                    let mut triggered_now = false;
                    if is_locate {
                        if let Ok(Ok(Some(box_res))) = tokio::time::timeout(
                            Duration::from_millis(1200),
                            ctx.sys1.locate_box(&t_text, &jpg),
                        )
                        .await
                            && box_res.present_prob >= 0.55
                        {
                            let (nx, ny) = box_res.center_norm();
                            let sx = bounds.left + (nx * bounds.width as f64).round() as i32;
                            let sy = bounds.top + (ny * bounds.height as f64).round() as i32;
                            if matches!(
                                tokio::task::spawn_blocking(move || click_at(sx, sy)).await,
                                Ok(Ok(()))
                            ) {
                                triggers += 1;
                                triggered_now = true;
                            }
                        }
                    } else if let Ok(Ok(Some(prob))) = tokio::time::timeout(
                        Duration::from_millis(1200),
                        ctx.sys1.ask_screen_yes_no(&q_text, &jpg),
                    )
                    .await
                        && prob >= 0.65
                    {
                        let fired = if let Some(ref vks) = key_vks {
                            let vks_c = vks.clone();
                            matches!(
                                tokio::task::spawn_blocking(move || send_combo(&vks_c)).await,
                                Ok(Ok(()))
                            )
                        } else {
                            let cx = bounds.left + bounds.width / 2;
                            let cy = bounds.top + bounds.height / 2;
                            matches!(
                                tokio::task::spawn_blocking(move || click_at(cx, cy)).await,
                                Ok(Ok(()))
                            )
                        };
                        if fired {
                            triggers += 1;
                            triggered_now = true;
                        }
                    }

                    let pause_ms = if triggered_now {
                        if is_locate { 90 } else { 140 }
                    } else {
                        40
                    };
                    if let Some(reason) =
                        self.sleep_interruptible(Duration::from_millis(pause_ms)).await
                    {
                        return StepOutcome::Abort(reason);
                    }
                }

                let elapsed = loop_t0.elapsed().as_millis() as u64;
                if triggers > 0 {
                    ctx.did_mutate_desktop = true;
                    ctx.did_verified_visual_change = true;
                }
                let desc = format!(
                    "Semantic reflex ({mode_norm}): {triggers} trigger(s) in {calls}/{eff_max} call(s)"
                );
                self.state
                    .push_step("Semantic Reflex", desc.clone(), elapsed);
                ctx.feedback_lines.push(desc);
                StepOutcome::Continue
            }
            AgentStep::WatchRegion {
                region,
                click_on_change,
                timeout_ms,
            } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let stop = Arc::clone(&self.task_cancel);
                let res = tokio::task::spawn_blocking(move || {
                    run_watch_region(region, click_on_change, timeout_ms, &stop)
                })
                .await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match res {
                    Ok(Ok(out)) => {
                        self.state
                            .push_step("Visual Watch", out.summary.clone(), elapsed);
                        ctx.feedback_lines.push(out.summary);
                    }
                    Ok(Err(e)) => {
                        let m = format!("WatchRegion error: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                    }
                    Err(e) => {
                        let m = format!("WatchRegion join error: {e}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                    }
                }
                StepOutcome::Continue
            }
            AgentStep::ClickVisualTargets {
                region,
                max_clicks,
                timeout_ms,
            } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let stop = Arc::clone(&self.task_cancel);
                let res = tokio::task::spawn_blocking(move || {
                    run_click_visual_targets(region, max_clicks, timeout_ms, &stop)
                })
                .await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match res {
                    Ok(Ok(out)) => {
                        self.state
                            .push_step("Visual Targets", out.summary.clone(), elapsed);
                        ctx.feedback_lines.push(out.summary);
                    }
                    Ok(Err(e)) => {
                        let m = format!("ClickVisualTargets error: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                    }
                    Err(e) => {
                        let m = format!("ClickVisualTargets join error: {e}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                    }
                }
                StepOutcome::Continue
            }
            AgentStep::FocusWindow { title } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let title_c = title.clone();
                let res = tokio::task::spawn_blocking(move || focus_open_window(&title_c)).await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match res {
                    Ok(Ok(win)) => {
                        ctx.target_hwnd = win.hwnd;
                        ctx.focus_restored = true;
                        ctx.did_verified_visual_change = true;
                        if let Some(r) = window_rect_for_hwnd(win.hwnd) {
                            ctx.win_rect = r;
                        }
                        let desc = format!(
                            "Focused \"{}\" ({})",
                            truncate_text(&win.title, 44),
                            win.process_name
                        );
                        self.state.push_step("FocusWindow", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        if let Some(reason) =
                            self.sleep_interruptible(Duration::from_millis(60)).await
                        {
                            return StepOutcome::Abort(reason);
                        }
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("FocusWindow failed: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines
                            .push(format!("FocusWindow join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::SwitchTab {
                target,
                fallback_url,
            } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let res = tokio::task::spawn_blocking(move || {
                    switch_to_tab_or_window(&target, fallback_url.as_deref())
                })
                .await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match res {
                    Ok(Ok((desc, new_hwnd))) => {
                        ctx.focus_restored = true;
                        ctx.did_verified_visual_change = true;
                        if let Some(h) = new_hwnd.or_else(current_non_self_foreground_hwnd) {
                            ctx.target_hwnd = h;
                            if let Some(r) = window_rect_for_hwnd(h) {
                                ctx.win_rect = r;
                            }
                        }
                        self.state.push_step("SwitchTab", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        if let Some(reason) =
                            self.sleep_interruptible(Duration::from_millis(90)).await
                        {
                            return StepOutcome::Abort(reason);
                        }
                        if let Some(fg) = current_non_self_foreground_hwnd() {
                            ctx.target_hwnd = fg;
                            if let Some(r) = window_rect_for_hwnd(fg) {
                                ctx.win_rect = r;
                            }
                        }
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("SwitchTab failed: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines
                            .push(format!("SwitchTab join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::SetDirective { rule } => {
                let clean = rule.trim().to_string();
                if !clean.is_empty() {
                    let mut g = self.directives.lock();
                    if !g.iter().any(|r| r.eq_ignore_ascii_case(&clean)) {
                        g.push(clean.clone());
                        if g.len() > 12 {
                            let excess = g.len() - 12;
                            g.drain(..excess);
                        }
                        save_directives(&g);
                    }
                    drop(g);
                    self.state
                        .push_step("Directive", format!("Saved: {clean}"), 0);
                    ctx.feedback_lines.push(format!("Saved standing directive: {clean}"));
                    self.sync_brain_state();
                }
                StepOutcome::Continue
            }
            AgentStep::ClearDirectives => {
                let mut g = self.directives.lock();
                g.clear();
                save_directives(&g);
                drop(g);
                self.sync_brain_state();
                self.state
                    .push_step("Directive", "Cleared all directives", 0);
                ctx.feedback_lines.push("Cleared all standing directives.".into());
                StepOutcome::Continue
            }
            AgentStep::Remember { fact } => {
                let clean = fact.trim().to_string();
                if !clean.is_empty() {
                    self.brain.lock().add_fact(&clean);
                    self.sync_brain_state();
                    self.state
                        .push_step("Brain", format!("Remembered: {clean}"), 0);
                    ctx.feedback_lines
                        .push(format!("Saved to YourJarvis profile memory: {clean}"));
                }
                StepOutcome::Continue
            }
            AgentStep::LearnPlaybook { app, lesson } => {
                let clean = lesson.trim().to_string();
                if !clean.is_empty() {
                    self.brain.lock().learn_playbook(&app, &clean);
                    self.sync_brain_state();
                    self.state
                        .push_step("Playbook", format!("[{app}] {clean}"), 0);
                    ctx.feedback_lines
                        .push(format!("Learned app playbook [{app}]: {clean}"));
                }
                StepOutcome::Continue
            }
            AgentStep::AnnotateScreen {
                id,
                kind,
                target,
                mut x,
                mut y,
                x2,
                y2,
                mut w,
                mut h,
                text,
                color,
                font_size,
                bg_color,
                border_radius,
                padding,
                anchor,
                duration_ms,
                clear_previous,
            } => {
                // Live UIA snap when `target` is provided so highlights land dead-center!
                if let Some(ref tgt) = target
                    && let Some(ref snap) = ctx.uia_snap
                    && let Some(el) = find_element_by_name(snap, tgt)
                {
                    let ew = (el.rect.right - el.rect.left).max(24);
                    let eh = (el.rect.bottom - el.rect.top).max(20);
                    if kind.eq_ignore_ascii_case("circle") {
                        let (cx, cy) = el.rect.center();
                        x = cx;
                        y = cy;
                        if w <= 0 {
                            w = ew + 18;
                        }
                        if h <= 0 {
                            h = eh + 18;
                        }
                    } else {
                        x = el.rect.left;
                        y = el.rect.top;
                        if w <= 0 {
                            w = ew;
                        }
                        if h <= 0 {
                            h = eh;
                        }
                    }
                }
                if x == 0 && y == 0 {
                    x = ctx.win_rect.left + ctx.win_rect.width / 4;
                    y = ctx.win_rect.top + ctx.win_rect.height / 4;
                }
                let ann = ScreenAnnotation {
                    id: id.clone(),
                    kind: kind.clone(),
                    x,
                    y,
                    x2,
                    y2,
                    w,
                    h,
                    text: text.clone(),
                    color: color.clone(),
                    font_size: font_size as f32,
                    bg_color: bg_color.clone(),
                    border_radius: border_radius as f32,
                    padding: padding as f32,
                    anchor: anchor.clone(),
                    duration_ms,
                    motion: None,
                };
                emit_annotation(Some(ann), clear_previous);
                let detail = if text.is_empty() {
                    format!("{kind} ({color}) at ({x},{y})")
                } else {
                    format!("{kind} \"{}\" ({color}, {}px)", truncate_text(&text, 40), font_size)
                };
                self.state.push_step("Annotate", detail.clone(), 0);
                ctx.feedback_lines.push(format!("Annotated screen: {detail}"));
                StepOutcome::Continue
            }
            AgentStep::Animate {
                text,
                x,
                y,
                duration_ms,
            } => {
                let step_t0 = Instant::now();
                let win = ctx.win_rect;
                let ax = x.unwrap_or(win.left + win.width / 2);
                let ay = y.unwrap_or(win.top + win.height / 2);
                let card_id = "ink_motion_card".to_string();

                // Show animated "Drawing it for you..." chalkboard placeholder immediately!
                let placeholder = ScreenAnnotation {
                    id: card_id.clone(),
                    kind: "animation".into(),
                    x: ax,
                    y: ay,
                    x2: ax,
                    y2: ay,
                    w: 400,
                    h: 260,
                    text: String::new(),
                    color: "#f5f7ff".into(),
                    font_size: 18.0,
                    bg_color: "dark".into(),
                    border_radius: 20.0,
                    padding: 16.0,
                    anchor: "center".into(),
                    duration_ms: 45_000,
                    motion: Some(InkMotion::being_made()),
                };
                emit_annotation(Some(placeholder), false);

                // Use the user's active configured model (never secretly downgrade to Flash Lite!)
                // with 1 retry on malformed JSON, matching Benson's AnimationWriter reliability.
                let mut side_cfg = self.cfg.lock().clone();
                if side_cfg.model_effort == ModelEffort::Off {
                    side_cfg.model_effort = ModelEffort::Low;
                }
                let mut parsed: Option<InkMotion> = None;
                let mut last_err = String::new();
                for attempt in 0..2 {
                    let side_prompt = if attempt == 0 {
                        format!(
                            "TEMPORARY SIDE TASK (reply ONLY with raw InkMotion JSON for this turn; return to normal desktop agent JSON on the next turn):\n{ANIMATION_WRITER_PROMPT}\n\nUser request: {text}\nWrite the InkMotion JSON now."
                        )
                    } else {
                        format!(
                            "TEMPORARY SIDE TASK (reply ONLY with raw InkMotion JSON):\nUser request: {text}\nPrevious output failed ({last_err}). Return ONLY compact raw valid JSON matching the InkMotion schema — no markdown fences, no commentary."
                        )
                    };
                    let side_res = tokio::time::timeout(
                        Duration::from_secs(36),
                        self.engine.prompt_isolated_side_turn(
                            &side_cfg,
                            ANIMATION_WRITER_PROMPT,
                            &side_prompt,
                        ),
                    )
                    .await;
                    match side_res {
                        Ok(Ok(raw)) => {
                            if let Some(m) = InkMotion::parse_json(&raw) {
                                parsed = Some(m);
                                break;
                            } else {
                                last_err = format!("invalid JSON: {}", truncate_text(raw.trim(), 90));
                            }
                        }
                        Ok(Err(e)) => {
                            last_err = format!("provider error: {}", truncate_text(&format!("{e:#}"), 90));
                        }
                        Err(_) => {
                            last_err = "timed out after 36s".into();
                        }
                    }
                }
                let elapsed = step_t0.elapsed().as_millis() as u64;

                if let Some(motion) = parsed {
                    let title_desc = if motion.title.trim().is_empty() {
                        truncate_text(&text, 40)
                    } else {
                        motion.title.clone()
                    };
                    let live_ann = ScreenAnnotation {
                        id: card_id,
                        kind: "animation".into(),
                        x: ax,
                        y: ay,
                        x2: ax,
                        y2: ay,
                        w: motion.width as i32,
                        h: motion.height as i32,
                        text: title_desc.clone(),
                        color: "#f5f7ff".into(),
                        font_size: 18.0,
                        bg_color: "dark".into(),
                        border_radius: 20.0,
                        padding: 16.0,
                        anchor: "center".into(),
                        duration_ms: duration_ms.clamp(5_000, 180_000),
                        motion: Some(motion),
                    };
                    emit_annotation(Some(live_ann), false);
                    ctx.did_verified_visual_change = true;
                    let desc = format!("Playing 60 FPS animation \"{title_desc}\"");
                    self.state.push_step("Animate", desc.clone(), elapsed);
                    ctx.feedback_lines.push(desc);
                    StepOutcome::Continue
                } else {
                    emit_annotation(None, true);
                    let desc = if last_err.is_empty() {
                        "Could not generate valid InkMotion JSON for animation.".to_string()
                    } else {
                        format!("Could not generate valid InkMotion JSON ({last_err}).")
                    };
                    self.state.push_step("Animate Error", desc.clone(), elapsed);
                    ctx.feedback_lines.push(desc);
                    StepOutcome::StopBatch
                }
            }
            AgentStep::ClearAnnotations => {
                emit_annotation(None, true);
                self.state
                    .push_step("Annotate", "Cleared screen annotations", 0);
                ctx.feedback_lines
                    .push("Cleared all on-screen annotations.".into());
                StepOutcome::Continue
            }
            AgentStep::RightClick { x, y } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let res = tokio::task::spawn_blocking(move || right_click_at(x, y)).await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match res {
                    Ok(Ok(())) => {
                        let desc = format!("Right-clicked ({x},{y})");
                        self.state.push_step("RightClick", desc.clone(), elapsed);
                        ctx.feedback_lines
                            .push(format!("{desc} -> context menu opened."));
                        let _ = self.sleep_interruptible(Duration::from_millis(120)).await;
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("RightClick ({x},{y}) failed: {e:#}");
                        self.state.push_step("Click Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines.push(format!("RightClick join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::MiddleClick { x, y } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let res = tokio::task::spawn_blocking(move || middle_click_at(x, y)).await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match res {
                    Ok(Ok(())) => {
                        let desc = format!("Middle-clicked ({x},{y})");
                        self.state.push_step("MiddleClick", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        let _ = self.sleep_interruptible(Duration::from_millis(70)).await;
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("MiddleClick ({x},{y}) failed: {e:#}");
                        self.state.push_step("Click Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines
                            .push(format!("MiddleClick join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::Hover { x, y } => {
                let step_t0 = Instant::now();
                let res = tokio::task::spawn_blocking(move || jarvis_input::hover_at(x, y)).await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match res {
                    Ok(Ok(())) => {
                        let desc = format!("Hovered ({x},{y})");
                        self.state.push_step("Hover", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        let _ = self.sleep_interruptible(Duration::from_millis(90)).await;
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("Hover ({x},{y}) failed: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines.push(format!("Hover join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::HoldClick {
                ref id,
                ref name,
                x,
                y,
                duration_ms,
                ref button,
            } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let coords = if let (Some(cx), Some(cy)) = (x, y) {
                    Some((cx, cy))
                } else if let Some(el_id) = id {
                    resolve_click_id(ctx.uia_snap.as_ref(), el_id)
                        .ok()
                        .map(|(cx, cy, _)| (cx, cy))
                } else if let Some(el_name) = name {
                    self.resolve_name_with_dec2(el_name, ctx)
                        .await
                        .ok()
                        .map(|(cx, cy, _)| (cx, cy))
                } else {
                    None
                };
                let Some((cx, cy)) = coords else {
                    let m = "HoldClick target not found.".to_string();
                    self.state.push_step("Click Miss", m.clone(), 0);
                    ctx.feedback_lines.push(m);
                    return StepOutcome::StopBatch;
                };
                let step_c = AgentStep::HoldClick {
                    id: id.clone(),
                    name: name.clone(),
                    x: Some(cx),
                    y: Some(cy),
                    duration_ms,
                    button: button.clone(),
                };
                let exec_res = tokio::task::spawn_blocking(move || {
                    execute_input_step(&step_c, Some((cx, cy)))
                })
                .await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match exec_res {
                    Ok(Ok(desc)) => {
                        ctx.did_verified_visual_change = true;
                        self.state.push_step("HoldClick", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("HoldClick failed: {e:#}");
                        self.state.push_step("Click Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines.push(format!("HoldClick join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::HoldKey { keys, duration_ms } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let step_c = AgentStep::HoldKey {
                    keys: keys.clone(),
                    duration_ms,
                };
                let exec_res =
                    tokio::task::spawn_blocking(move || execute_input_step(&step_c, None)).await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match exec_res {
                    Ok(Ok(desc)) => {
                        self.state.push_step("HoldKey", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("HoldKey failed: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines.push(format!("HoldKey join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::LocateClick {
                target,
                double,
                button,
            } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                if ctx.sys1.jev.is_none() {
                    ctx.requested_screenshot = Some((Some("360p".into()), None, false));
                    ctx.feedback_lines.push(format!(
                        "Jev visual locator not configured; attached 360p screenshot to locate `{target}` directly."
                    ));
                    return StepOutcome::StopBatch;
                }
                let rect = foreground_window_rect()
                    .map(|(_, r)| r)
                    .unwrap_or(ctx.win_rect);
                let shield = ctx.shield_on;
                let cap = tokio::task::spawn_blocking(move || -> Result<_> {
                    let mut img = capture_region_rgb(rect, 854, 480)?;
                    if shield {
                        let sensitive = enumerate_sensitive_window_rects();
                        let _ = redact_rects_in_image(&mut img, &sensitive);
                    }
                    let bounds = img.bounds();
                    let jpg = img.encode_jpeg(68)?;
                    Ok((bounds, jpg))
                })
                .await;

                let Ok(Ok((bounds, jpg))) = cap else {
                    ctx.feedback_lines.push("Visual capture failed for locate_click.".into());
                    return StepOutcome::StopBatch;
                };

                match tokio::time::timeout(
                    Duration::from_millis(2500),
                    ctx.sys1.locate_box(&target, &jpg),
                )
                .await
                {
                    Ok(Ok(Some(box_res))) => {
                        let (nx, ny) = box_res.center_norm();
                        let sx = bounds.left + (nx * bounds.width as f64).round() as i32;
                        let sy = bounds.top + (ny * bounds.height as f64).round() as i32;
                        let btn = button.as_deref().unwrap_or("left").to_ascii_lowercase();
                        let btn_c = btn.clone();
                        let click_res = tokio::task::spawn_blocking(move || {
                            if btn_c == "right" {
                                right_click_at(sx, sy)
                            } else if btn_c == "middle" {
                                middle_click_at(sx, sy)
                            } else if double {
                                double_click_at(sx, sy)
                            } else {
                                click_at(sx, sy)
                            }
                        })
                        .await;
                        let elapsed = step_t0.elapsed().as_millis() as u64;
                        if matches!(click_res, Ok(Ok(()))) {
                            ctx.did_verified_visual_change = true;
                            let verb = if btn == "right" {
                                "Right-clicked"
                            } else if btn == "middle" {
                                "Middle-clicked"
                            } else {
                                "Clicked"
                            };
                            self.state.push_step(
                                "Jev Box",
                                format!(
                                    "{verb} \"{target}\" at ({sx},{sy}) · {:.0}%",
                                    box_res.present_prob * 100.0
                                ),
                                elapsed,
                            );
                            ctx.feedback_lines.push(format!(
                                "Jev Box {verb} `{target}` at ({sx},{sy}) ({:.0}%).",
                                box_res.present_prob * 100.0
                            ));
                            if btn == "right" {
                                let _ = self.sleep_interruptible(Duration::from_millis(120)).await;
                            }
                            StepOutcome::Continue
                        } else {
                            ctx.feedback_lines.push(format!("Click failed at ({sx},{sy})."));
                            StepOutcome::StopBatch
                        }
                    }
                    _ => {
                        let elapsed = step_t0.elapsed().as_millis() as u64;
                        self.state.push_step(
                            "Jev Box",
                            format!("Target \"{target}\" not visible; attaching 360p screenshot"),
                            elapsed,
                        );
                        ctx.requested_screenshot = Some((Some("360p".into()), None, false));
                        ctx.feedback_lines.push(format!(
                            "Jev Box did not find `{target}` clearly; attached 360p screenshot."
                        ));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::LocateType {
                target,
                text,
                clear,
                press_enter,
            } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();

                // Fast-path 0ms UIA check before spending ~350ms on a Jev Box visual call!
                // Reject Windows Taskbar strip coordinates (`!work_area.contains(ux, uy)`) unless
                // the user explicitly asked for Taskbar / Start / Windows Search so a YouTube/X
                // search request NEVER clicks the Taskbar Search button and opens Edge!
                let work_area = primary_work_area_rect();
                if let Ok((ux, uy, ulabel)) = resolve_click_name(ctx.uia_snap.as_ref(), &target)
                    && !is_taskbar_coordinate_blocked(&target, ux, uy, work_area)
                {
                    let step_c = AgentStep::LocateType {
                        target: target.clone(),
                        text: text.clone(),
                        clear,
                        press_enter,
                    };
                    let type_res = tokio::task::spawn_blocking(move || {
                        execute_input_step(&step_c, Some((ux, uy)))
                    })
                    .await;
                    let elapsed = step_t0.elapsed().as_millis() as u64;
                    if matches!(type_res, Ok(Ok(_))) {
                        ctx.did_verified_visual_change = true;
                        let enter_s = if press_enter { " + Enter" } else { "" };
                        let desc = format!(
                            "Typed \"{}\"{enter_s} into UIA {ulabel} at ({ux},{uy})",
                            truncate_text(&text, 32)
                        );
                        self.state.push_step("LocateType (UIA)", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        if press_enter {
                            let _ = self.sleep_interruptible(Duration::from_millis(45)).await;
                        }
                        return StepOutcome::Continue;
                    }
                }

                if ctx.sys1.jev.is_none() {
                    ctx.requested_screenshot = Some((Some("360p".into()), None, false));
                    ctx.feedback_lines.push(format!(
                        "Jev visual locator not configured; attached 360p screenshot to locate `{target}`."
                    ));
                    return StepOutcome::StopBatch;
                }
                let rect = foreground_window_rect()
                    .map(|(_, r)| r)
                    .unwrap_or(ctx.win_rect);
                let shield = ctx.shield_on;
                let cap = tokio::task::spawn_blocking(move || -> Result<_> {
                    let mut img = capture_region_rgb(rect, 854, 480)?;
                    if shield {
                        let sensitive = enumerate_sensitive_window_rects();
                        let _ = redact_rects_in_image(&mut img, &sensitive);
                    }
                    let bounds = img.bounds();
                    let jpg = img.encode_jpeg(68)?;
                    Ok((bounds, jpg))
                })
                .await;

                let Ok(Ok((bounds, jpg))) = cap else {
                    ctx.feedback_lines.push("Visual capture failed for locate_type.".into());
                    return StepOutcome::StopBatch;
                };

                match tokio::time::timeout(
                    Duration::from_millis(2500),
                    ctx.sys1.locate_box(&target, &jpg),
                )
                .await
                {
                    Ok(Ok(Some(box_res))) if box_res.present_prob >= 0.45 => {
                        let (nx, ny) = box_res.center_norm();
                        let sx = bounds.left + (nx * bounds.width as f64).round() as i32;
                        let sy = bounds.top + (ny * bounds.height as f64).round() as i32;
                        let text_c = text.clone();
                        let step_c = AgentStep::LocateType {
                            target: target.clone(),
                            text: text_c,
                            clear,
                            press_enter,
                        };
                        let type_res = tokio::task::spawn_blocking(move || {
                            execute_input_step(&step_c, Some((sx, sy)))
                        })
                        .await;
                        let elapsed = step_t0.elapsed().as_millis() as u64;
                        match type_res {
                            Ok(Ok(_)) => {
                                ctx.did_verified_visual_change = true;
                                let enter_s = if press_enter { " + Enter" } else { "" };
                                let desc = format!(
                                    "Typed \"{}\"{enter_s} into \"{target}\" at ({sx},{sy}) · {:.0}%",
                                    truncate_text(&text, 32),
                                    box_res.present_prob * 100.0
                                );
                                self.state.push_step("Jev LocateType", desc.clone(), elapsed);
                                ctx.feedback_lines.push(desc);
                                if press_enter {
                                    let _ = self
                                        .sleep_interruptible(Duration::from_millis(45))
                                        .await;
                                }
                                StepOutcome::Continue
                            }
                            Ok(Err(e)) => {
                                let m = format!("locate_type failed on `{target}`: {e:#}");
                                self.state.push_step("Action Error", m.clone(), elapsed);
                                ctx.feedback_lines.push(m);
                                StepOutcome::StopBatch
                            }
                            Err(e) => {
                                ctx.feedback_lines.push(format!("locate_type join error: {e}"));
                                StepOutcome::StopBatch
                            }
                        }
                    }
                    _ => {
                        let elapsed = step_t0.elapsed().as_millis() as u64;
                        self.state.push_step(
                            "Jev LocateType",
                            format!("Target \"{target}\" not found; attaching 360p screenshot"),
                            elapsed,
                        );
                        ctx.requested_screenshot = Some((Some("360p".into()), None, false));
                        ctx.feedback_lines.push(format!(
                            "Jev Box did not find input `{target}`; attached 360p screenshot."
                        ));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::AskUser {
                question,
                x,
                y,
                color,
                bg_color,
                font_size,
                duration_ms,
            } => {
                let win = ctx.win_rect;
                let default_x = win.left + ((win.width as f64) * 0.72).round() as i32;
                let default_y = win.top + ((win.height as f64) * 0.36).round() as i32;
                let ax = x.unwrap_or(default_x);
                let ay = y.unwrap_or(default_y);
                let ann = ScreenAnnotation {
                    id: "ask_user_card".into(),
                    kind: "card".into(),
                    x: ax,
                    y: ay,
                    x2: ax,
                    y2: ay,
                    w: 380,
                    h: 88,
                    text: question.clone(),
                    color: if color.trim().is_empty() {
                        "#f5f7ff".into()
                    } else {
                        color
                    },
                    font_size: if font_size == 0 {
                        20.0
                    } else {
                        font_size as f32
                    },
                    bg_color: if bg_color.trim().is_empty() {
                        "dark".into()
                    } else {
                        bg_color
                    },
                    border_radius: 18.0,
                    padding: 20.0,
                    anchor: "center".into(),
                    duration_ms: duration_ms.clamp(10_000, 300_000),
                    motion: None,
                };
                emit_annotation(Some(ann), false);
                *self.waiting_user_task.lock() = Some((goal_hint.to_string(), question.clone()));
                self.state.push_step(
                    "AskUser",
                    format!("Waiting for reply: {}", truncate_text(&question, 56)),
                    0,
                );
                ctx.feedback_lines.push(format!("Asked user: {question}"));
                StepOutcome::AwaitUser(question)
            }
            AgentStep::TypeText {
                ref text,
                ref id,
                ref name,
                clear,
                press_enter,
            } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let target_coords = if let Some(el_id) = id {
                    match resolve_click_id(ctx.uia_snap.as_ref(), el_id) {
                        Ok((cx, cy, _)) => Some((cx, cy)),
                        Err(e) => {
                            let m = format!("{e:#}");
                            self.state.push_step("Input Miss", m.clone(), 0);
                            ctx.feedback_lines.push(m);
                            return StepOutcome::StopBatch;
                        }
                    }
                } else if let Some(el_name) = name {
                    match self.resolve_name_with_dec2(el_name, ctx).await {
                        Ok((cx, cy, _)) => Some((cx, cy)),
                        Err(e) => {
                            let m = format!("{e:#}");
                            self.state.push_step("Input Miss", m.clone(), 0);
                            ctx.feedback_lines.push(m);
                            return StepOutcome::StopBatch;
                        }
                    }
                } else {
                    None
                };

                let step_clone = AgentStep::TypeText {
                    text: text.clone(),
                    id: id.clone(),
                    name: name.clone(),
                    clear,
                    press_enter,
                };
                let had_target = target_coords.is_some();
                let exec_res = tokio::task::spawn_blocking(move || {
                    execute_input_step(&step_clone, target_coords)
                })
                .await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match exec_res {
                    Ok(Ok(desc)) => {
                        if had_target {
                            ctx.did_verified_visual_change = true;
                        }
                        self.state.push_step("TypeText", desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        if let Some(reason) =
                            self.sleep_interruptible(Duration::from_millis(45)).await
                        {
                            return StepOutcome::Abort(reason);
                        }
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("TypeText failed: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines.push(format!("TypeText join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::Click { x, y } | AgentStep::DoubleClick { x, y } => {
                ctx.did_mutate_desktop = true;
                let is_double = matches!(step, AgentStep::DoubleClick { .. });
                let step_t0 = Instant::now();
                let win_rect = ctx.win_rect;
                let before = tokio::task::spawn_blocking(move || capture_luma_thumb(win_rect))
                    .await
                    .ok()
                    .and_then(|r| r.ok());

                let step_clone = step.clone();
                let exec_res =
                    tokio::task::spawn_blocking(move || execute_input_step(&step_clone, None))
                        .await;

                match exec_res {
                    Ok(Ok(desc)) => {
                        let (changed, diff_ms) = if let Some(b) = before {
                            tokio::task::spawn_blocking(move || {
                                let (ch, _, ms) = wait_for_visual_change(&b, 380, 30);
                                (ch, ms)
                            })
                            .await
                            .unwrap_or((false, 0))
                        } else {
                            (true, 0)
                        };
                        let total_ms = step_t0.elapsed().as_millis() as u64;
                        if changed {
                            ctx.did_verified_visual_change = true;
                            self.state.push_step(
                                if is_double { "DoubleClick" } else { "Click" },
                                format!("{desc} (diff={diff_ms}ms)"),
                                total_ms,
                            );
                            ctx.feedback_lines
                                .push(format!("{desc} -> visual change ({diff_ms}ms)."));
                            StepOutcome::Continue
                        } else {
                            let hint = if thought.is_empty() {
                                goal_hint.to_string()
                            } else {
                                thought.to_string()
                            };
                            ctx.last_no_effect = Some((x, y, hint));
                            self.state.push_step(
                                "No Effect",
                                format!("{desc} unchanged"),
                                total_ms,
                            );
                            ctx.feedback_lines.push(format!(
                                "{desc} -> NO_EFFECT. Zooming 4x4 SoM around ({x},{y})."
                            ));
                            StepOutcome::StopBatch
                        }
                    }
                    Ok(Err(e)) => {
                        let m = format!("Click ({x},{y}) failed: {e:#}");
                        self.state.push_step(
                            "Click Error",
                            m.clone(),
                            step_t0.elapsed().as_millis() as u64,
                        );
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines.push(format!("Click join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
            AgentStep::ClickId { ref id } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let resolved = match resolve_click_id(ctx.uia_snap.as_ref(), id) {
                    Ok(r) => r,
                    Err(e) => {
                        let m = format!("{e:#}");
                        self.state.push_step("Click Miss", m.clone(), 0);
                        ctx.feedback_lines.push(m);
                        return StepOutcome::StopBatch;
                    }
                };
                self.finish_resolved_click(step, resolved, step_t0, ctx)
                    .await
            }
            AgentStep::ClickName { ref name, .. } => {
                ctx.did_mutate_desktop = true;
                let step_t0 = Instant::now();
                let resolved = match self.resolve_name_with_dec2(name, ctx).await {
                    Ok(r) => r,
                    Err(e) => {
                        let m = format!("{e:#}");
                        self.state.push_step("Click Miss", m.clone(), 0);
                        ctx.feedback_lines.push(m);
                        return StepOutcome::StopBatch;
                    }
                };
                self.finish_resolved_click(step, resolved, step_t0, ctx)
                    .await
            }
            AgentStep::DrawStrokes { strokes } => {
                ctx.did_mutate_desktop = true;
                ctx.needs_visual_verify = true;
                let step_t0 = Instant::now();
                let mut drawn = 0usize;
                let mut draw_err: Option<String> = None;

                for stroke in strokes {
                    if let Some(reason) = self.check_abort() {
                        return StepOutcome::Abort(reason);
                    }
                    if stroke.len() < 2 {
                        continue;
                    }
                    let pts: Vec<(i32, i32)> = stroke.iter().map(|p| (p[0], p[1])).collect();
                    let res = tokio::task::spawn_blocking(move || drag_path(&pts, 2)).await;
                    match res {
                        Ok(Ok(())) => {
                            drawn += 1;
                            if let Some(reason) =
                                self.sleep_interruptible(Duration::from_millis(8)).await
                            {
                                return StepOutcome::Abort(reason);
                            }
                        }
                        Ok(Err(e)) => {
                            draw_err = Some(format!("DrawStrokes failed: {e:#}"));
                            break;
                        }
                        Err(e) => {
                            draw_err = Some(format!("DrawStrokes join error: {e}"));
                            break;
                        }
                    }
                }

                let elapsed = step_t0.elapsed().as_millis() as u64;
                if let Some(m) = draw_err {
                    self.state.push_step("Draw Error", m.clone(), elapsed);
                    ctx.feedback_lines.push(m);
                    return StepOutcome::StopBatch;
                }
                let desc = format!("Drew {drawn} stroke(s)");
                self.state.push_step("DrawStrokes", desc.clone(), elapsed);
                ctx.feedback_lines.push(desc);
                StepOutcome::Continue
            }
            other => {
                if !matches!(other, AgentStep::ListApps { .. }) {
                    ctx.did_mutate_desktop = true;
                }
                if matches!(other, AgentStep::Drag { .. }) {
                    ctx.needs_visual_verify = true;
                }
                let changes_window = matches!(
                    other,
                    AgentStep::OpenApp { .. }
                        | AgentStep::OpenUrl { .. }
                        | AgentStep::WebSearch { .. }
                );
                let is_open_app = matches!(other, AgentStep::OpenApp { .. });
                let prev_fg_hwnd = if changes_window {
                    ctx.focus_restored = true;
                    current_non_self_foreground_hwnd().unwrap_or(ctx.target_hwnd)
                } else {
                    0
                };
                let settle_ms = match &other {
                    AgentStep::OpenApp { .. } => 0,
                    AgentStep::OpenUrl { .. } => 0,
                    AgentStep::WebSearch { .. } => 0,
                    AgentStep::WindowArrange { .. } => 30,
                    AgentStep::Drag { .. } => 25,
                    AgentStep::Hotkey { .. } => 22,
                    AgentStep::ClipboardWrite { .. } => 28,
                    AgentStep::Scroll { .. } => 35,
                    AgentStep::ListApps { .. } => 0,
                    _ => 25,
                };
                let kind_label = match &other {
                    AgentStep::OpenUrl { .. } => "OpenUrl",
                    AgentStep::WebSearch { .. } => "WebSearch",
                    AgentStep::WindowArrange { .. } => "Window",
                    AgentStep::OpenApp { .. } => "OpenApp",
                    AgentStep::ListApps { .. } => "ListApps",
                    AgentStep::Drag { .. } => "Drag",
                    AgentStep::DragDrop { .. } => "DragDrop",
                    AgentStep::ClipboardWrite { .. } => "Clipboard",
                    AgentStep::Hotkey { .. } => "Hotkey",
                    AgentStep::Scroll { .. } => "Scroll",
                    _ => "Action",
                };
                let step_t0 = Instant::now();
                let exec_res =
                    tokio::task::spawn_blocking(move || execute_input_step(&other, None)).await;
                let elapsed = step_t0.elapsed().as_millis() as u64;
                match exec_res {
                    Ok(Ok(desc)) => {
                        self.state.push_step(kind_label, desc.clone(), elapsed);
                        ctx.feedback_lines.push(desc);
                        if matches!(
                            kind_label,
                            "OpenApp" | "OpenUrl" | "WebSearch" | "Window"
                        ) {
                            ctx.did_verified_visual_change = true;
                        }
                        if changes_window {
                            // Poll dynamically until the newly launched app/browser window activates
                            // (up to 1500ms for OpenApp, 900ms for OpenUrl) so slow MSIX apps like
                            // Paint never lose focus back to the previous window!
                            let max_poll = Duration::from_millis(if is_open_app { 1500 } else { 900 });
                            let poll_start = Instant::now();
                            let mut activated_new = false;
                            while poll_start.elapsed() < max_poll {
                                if let Some(reason) =
                                    self.sleep_interruptible(Duration::from_millis(40)).await
                                {
                                    return StepOutcome::Abort(reason);
                                }
                                if let Some(fg) = current_non_self_foreground_hwnd() {
                                    if fg != prev_fg_hwnd {
                                        ctx.target_hwnd = fg;
                                        if let Some(r) = window_rect_for_hwnd(fg) {
                                            ctx.win_rect = r;
                                        }
                                        activated_new = true;
                                        break;
                                    }
                                    if !is_open_app && poll_start.elapsed() >= Duration::from_millis(140) {
                                        // OpenUrl inside an already-foreground browser stays on same HWND.
                                        ctx.target_hwnd = fg;
                                        if let Some(r) = window_rect_for_hwnd(fg) {
                                            ctx.win_rect = r;
                                        }
                                        break;
                                    }
                                }
                            }
                            if activated_new
                                && let Some(reason) =
                                    self.sleep_interruptible(Duration::from_millis(120)).await
                            {
                                return StepOutcome::Abort(reason);
                            }
                        } else if settle_ms > 0
                            && let Some(reason) = self
                                .sleep_interruptible(Duration::from_millis(settle_ms))
                                .await
                        {
                            return StepOutcome::Abort(reason);
                        }
                        StepOutcome::Continue
                    }
                    Ok(Err(e)) => {
                        let m = format!("{kind_label} failed: {e:#}");
                        self.state.push_step("Action Error", m.clone(), elapsed);
                        ctx.feedback_lines.push(m);
                        StepOutcome::StopBatch
                    }
                    Err(e) => {
                        ctx.feedback_lines
                            .push(format!("{kind_label} join error: {e}"));
                        StepOutcome::StopBatch
                    }
                }
            }
        }
    }

    async fn finish_resolved_click(
        &self,
        step: AgentStep,
        resolved: (i32, i32, String),
        step_t0: Instant,
        ctx: &mut TurnExecContext,
    ) -> StepOutcome {
        let (cx, cy, label) = resolved;
        let win_rect = ctx.win_rect;
        let before = tokio::task::spawn_blocking(move || capture_luma_thumb(win_rect))
            .await
            .ok()
            .and_then(|r| r.ok());

        let step_clone = step.clone();
        let exec_res = tokio::task::spawn_blocking(move || {
            execute_input_step(&step_clone, Some((cx, cy)))
        })
        .await;

        match exec_res {
            Ok(Ok(desc)) => {
                // UIA-resolved click: coordinates came directly from Windows UIA bounding box,
                // so a small toolbar/ribbon button or already-selected Paint tool/color often
                // changes <1% of the window. Cap diff check at 140ms and NEVER halt the batch or
                // trigger a wasteful Jev Box 4x4 zoom retry on a UIA-resolved click!
                let (changed, diff_ms) = if let Some(b) = before {
                    tokio::task::spawn_blocking(move || {
                        let (ch, _, ms) = wait_for_visual_change(&b, 140, 25);
                        (ch, ms)
                    })
                    .await
                    .unwrap_or((false, 0))
                } else {
                    (true, 0)
                };
                let total_ms = step_t0.elapsed().as_millis() as u64;
                if changed {
                    ctx.did_verified_visual_change = true;
                    self.state.push_step(
                        "Click",
                        format!("{label} ({cx},{cy}) diff={diff_ms}ms"),
                        total_ms,
                    );
                    ctx.feedback_lines
                        .push(format!("{desc} [{label}] -> visual change ({diff_ms}ms)."));
                } else {
                    self.state.push_step(
                        "Click",
                        format!("{label} ({cx},{cy}) (UIA clicked)"),
                        total_ms,
                    );
                    ctx.feedback_lines
                        .push(format!("{desc} [{label}] -> UIA clicked (subtle/already selected)."));
                }
                StepOutcome::Continue
            }
            Ok(Err(e)) => {
                let m = format!("Click [{label}] failed: {e:#}");
                self.state.push_step(
                    "Click Error",
                    m.clone(),
                    step_t0.elapsed().as_millis() as u64,
                );
                ctx.feedback_lines.push(m);
                StepOutcome::StopBatch
            }
            Err(e) => {
                ctx.feedback_lines.push(format!("Click join error: {e}"));
                StepOutcome::StopBatch
            }
        }
    }

    async fn ensure_provider_ready(&self, cfg: &JarvisConfig) -> Result<()> {
        if AcpClient::supports_acp(cfg.provider) && !self.engine.is_acp_connected(cfg.provider).await
        {
            self.state.update(|s| {
                s.provider = cfg.provider;
                s.provider_status = format!("Connecting {}…", cfg.provider.display_name());
            });
            let model = cfg.effective_model();
            self.engine
                .prewarm_acp_session(cfg.provider, CORE_SYSTEM_PROMPT, &model, cfg.model_effort)
                .await?;
            self.state.update(|s| {
                s.provider = cfg.provider;
                s.provider_status = format!("{} · Ready", cfg.provider.display_name());
            });
            return Ok(());
        }
        self.engine.ensure_ready(cfg).await?;
        if AcpClient::supports_acp(cfg.provider) {
            self.state.update(|s| {
                s.provider = cfg.provider;
                s.provider_status = format!("{} · Ready", cfg.provider.display_name());
            });
        }
        Ok(())
    }

    /// Pauses cleanly for user voice/text input without killing the task, polluting DesktopBrain
    /// with an unfinished episode, or triggering post-action DEC-2 verification.
    fn finish_awaiting_user(&self, question: String, badge: &str, seq: u64) {
        self.clear_in_progress(seq);
        self.state.update(|s| {
            s.phase = IslandPhase::Answer;
            s.status_line = "Waiting for your reply…".into();
            s.answer_text = question;
            s.tier_badge = badge.to_string();
        });
        self.schedule_auto_collapse(seq, Duration::from_secs(30));
    }

    fn finish_done(
        &self,
        summary: String,
        goal_t0: Instant,
        badge: &str,
        seq: u64,
        did_mutate_desktop: bool,
        provider_label_override: Option<String>,
        root_goal: &str,
    ) {
        self.clear_in_progress(seq);
        if summary.trim_end().ends_with('?') && !root_goal.trim().is_empty() {
            *self.last_open_question.lock() =
                Some((root_goal.to_string(), summary.clone(), Instant::now()));
        } else {
            *self.last_open_question.lock() = None;
        }
        let total_ms = goal_t0.elapsed().as_millis() as u64;
        self.state.push_step("Done", summary.clone(), total_ms);
        let status_str = format!("Done · {:.1}s", total_ms as f64 / 1000.0);
        let eff_model = self.cfg.lock().effective_model();

        let (session_id, run_record) = {
            let snap = self.state.read();
            let sid = if snap.current_session_id.is_empty() {
                SessionArchive::new_session_id()
            } else {
                snap.current_session_id.clone()
            };
            let provider_label = provider_label_override
                .unwrap_or_else(|| format!("{} · {}", snap.provider.display_name(), eff_model));
            let rec = RunRecord {
                goal: snap.active_goal.clone(),
                status_line: status_str.clone(),
                answer_text: summary.clone(),
                duration_ms: total_ms,
                provider_label,
                steps: snap.timeline.clone(),
            };
            (sid, rec)
        };

        let saved_sessions = if !run_record.goal.is_empty() {
            self.conversation_memory
                .lock()
                .record(&run_record.goal, &run_record.answer_text);
            let mut arc = self.archive.lock();
            arc.record_run(&session_id, run_record.clone());
            let _ = arc.save();
            Some(arc.sessions.clone())
        } else {
            None
        };

        // Record distilled episode into YourJarvis's own living brain & embed asynchronously
        // with `gemini-embedding-2` (768d) in the background (+0 ms added to user response!).
        if !run_record.goal.is_empty() {
            let app_hint = self
                .state
                .read()
                .timeline
                .iter()
                .find_map(|st| {
                    if st.kind == "FocusWindow" || st.kind == "OpenApp" {
                        Some(st.detail.clone())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| "desktop".to_string());
            let ep_id_opt = self.brain.lock().record_episode_checked(
                &app_hint,
                &run_record.goal,
                &run_record.answer_text,
                did_mutate_desktop,
            );
            if let Some(ep_id) = ep_id_opt {
                let brain_bg = Arc::clone(&self.brain);
                let dirs_bg = Arc::clone(&self.directives);
                let state_bg = self.state.clone();
                let sys1_bg = self.sys1.lock().clone();
                let doc_text = format!("{} -> {}", run_record.goal, run_record.answer_text);
                tokio::spawn(async move {
                    if let Ok(Some(emb)) = sys1_bg.embed_document(&app_hint, &doc_text).await {
                        let summary_opt = {
                            let mut b = brain_bg.lock();
                            if b.attach_episode_embedding(&ep_id, &emb.model, emb.values) {
                                let d = dirs_bg.lock().clone();
                                Some(b.summary(&d))
                            } else {
                                None
                            }
                        };
                        if let Some(sum) = summary_opt {
                            state_bg.update(|s| s.brain = sum);
                        }
                    }
                });
            }
            self.sync_brain_state();
        }

        let display_secs = answer_display_secs(&summary, false);
        self.state.update(|s| {
            s.tier_badge = badge.to_string();
            s.phase = IslandPhase::Answer;
            s.status_line = status_str;
            s.answer_text = summary;
            if let Some(sessions) = saved_sessions {
                s.saved_sessions = sessions;
            }
        });
        self.schedule_auto_collapse(seq, Duration::from_secs(display_secs));

        // Background ACP rotation + prewarm: when budget reaches 4 tasks or 3 screenshots,
        // rotate and prewarm a fresh ACP session AFTER the user already has their answer so the
        // next task starts with 0ms cold-start stall!
        let should_bg_rotate = {
            let mut b = self.acp_budget.lock();
            b.0 += 1;
            if b.0 >= 4 || b.1 >= 3 {
                *b = (0, 0);
                true
            } else {
                false
            }
        };
        if should_bg_rotate {
            let cfg_snap = self.cfg.lock().clone();
            if AcpClient::supports_acp(cfg_snap.provider) {
                let engine_bg = self.engine.clone();
                let run_seq_bg = Arc::clone(&self.run_seq);
                let run_lock_bg = Arc::clone(&self.run_lock);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    if run_seq_bg.load(Ordering::SeqCst) != seq {
                        return;
                    }
                    let Ok(_guard) = run_lock_bg.try_lock() else {
                        return;
                    };
                    if run_seq_bg.load(Ordering::SeqCst) != seq {
                        return;
                    }
                    engine_bg.reset_session().await;
                    let model = cfg_snap.effective_model();
                    let _ = engine_bg
                        .prewarm_acp_session(
                            cfg_snap.provider,
                            CORE_SYSTEM_PROMPT,
                            &model,
                            cfg_snap.model_effort,
                        )
                        .await;
                });
            }
        }
    }

    fn restore_badge(&self, badge: &str) {
        self.state.update(|s| s.tier_badge = badge.to_string());
    }

    fn check_abort(&self) -> Option<AbortReason> {
        if self.anticheat_active.lock().is_some() {
            return Some(AbortReason::AntiCheat);
        }
        if self.cfg.lock().user_yield
            && let Some(ref y) = self.user_yield
            && y.is_yielded()
        {
            return Some(AbortReason::UserYield);
        }
        if self.task_cancel.load(Ordering::Relaxed) {
            return Some(AbortReason::Cancelled);
        }
        None
    }

    async fn wait_for_abort(&self) -> AbortReason {
        loop {
            if self.anticheat_active.lock().is_some() {
                return AbortReason::AntiCheat;
            }
            if self.task_cancel.load(Ordering::Relaxed) {
                return AbortReason::Cancelled;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn sleep_interruptible(&self, duration: Duration) -> Option<AbortReason> {
        let deadline = tokio::time::Instant::now() + duration;
        while tokio::time::Instant::now() < deadline {
            if let Some(reason) = self.check_abort() {
                if reason == AbortReason::UserYield && self.wait_out_user_pause().await {
                    continue;
                }
                return Some(reason);
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(rem.min(Duration::from_millis(40))).await;
        }
        match self.check_abort() {
            Some(AbortReason::UserYield) => {
                if self.wait_out_user_pause().await {
                    None
                } else {
                    self.check_abort()
                }
            }
            other => other,
        }
    }

    /// Smart Quiet Yield: waits calmly while the user moves mouse/keyboard during a physical
    /// pointer/keyboard action, then silently resumes once human hands stay idle for 900 ms
    /// (without flashing alarming "Waiting for your mouse" banners).
    async fn wait_out_user_pause(&self) -> bool {
        let Some(ref y) = self.user_yield else {
            return true;
        };
        loop {
            if self.anticheat_active.lock().is_some() || self.task_cancel.load(Ordering::Relaxed) {
                return false;
            }
            if !self.cfg.lock().user_yield {
                y.reset_yield();
                break;
            }
            if y.last_human_input_ms_ago() >= 900 {
                y.reset_yield();
                break;
            }
            tokio::time::sleep(Duration::from_millis(45)).await;
        }
        true
    }

    fn handle_abort(&self, reason: AbortReason, seq: u64) {
        self.clear_in_progress(seq);
        match reason {
            AbortReason::UserYield => {
                // Only reached if user explicitly aborted while paused.
                self.state.update(|s| {
                    s.phase = IslandPhase::Yielded;
                    s.status_line = "Paused — you're in control".into();
                });
                self.schedule_auto_collapse(seq, Duration::from_secs(3));
            }
            AbortReason::AntiCheat => {
                self.task_cancel.store(true, Ordering::SeqCst);
                let proc_name = self
                    .anticheat_active
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "Anti-Cheat".into());
                self.state
                    .push_step("Safety", format!("Auto-Sleep ({proc_name})"), 0);
                self.state.update(|s| {
                    s.phase = IslandPhase::Yielded;
                    s.status_line = format!("Auto-Sleep (Anti-Cheat: {proc_name})");
                });
            }
            AbortReason::Cancelled => {
                self.state.push_step("Stopped", "Task cancelled", 0);
                self.state.update(|s| {
                    if s.phase == IslandPhase::Working {
                        s.phase = IslandPhase::Ambient;
                        s.status_line = "Stopped".into();
                    }
                });
            }
        }
    }

    fn schedule_auto_collapse(&self, expected_seq: u64, after: Duration) {
        let state = self.state.clone();
        let seq = Arc::clone(&self.run_seq);
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            if seq.load(Ordering::SeqCst) == expected_seq {
                state.update(|s| {
                    if matches!(s.phase, IslandPhase::Answer | IslandPhase::Yielded) {
                        if s.live_mode_active {
                            s.phase = IslandPhase::Listening;
                            s.status_line = "Live · Listening".into();
                        } else if s.voice_active {
                            s.phase = IslandPhase::Listening;
                            s.status_line = format!("Voice Live ({})", s.voice_language.badge());
                        } else {
                            s.phase = IslandPhase::Ambient;
                            s.status_line = "Ready".into();
                        }
                    }
                });
            }
        });
    }

    /// Compact long-term memory block injected into Gemini Live 1's permanent `systemInstruction`
    /// (never evicted by `slidingWindow` context compression).
    pub fn live_memory_bootstrap_block(&self) -> String {
        let mut out = String::new();
        let dirs = self.directives.lock().clone();
        let (facts, recent_eps) = {
            let b = self.brain.lock();
            let f: Vec<String> = b.facts.iter().take(12).cloned().collect();
            let e: Vec<String> = b
                .episodes
                .iter()
                .rev()
                .take(4)
                .map(|ep| format!("[{}] {} -> {}", ep.app, ep.goal, ep.outcome))
                .collect();
            (f, e)
        };
        if !facts.is_empty() {
            out.push_str("USER FACTS:\n");
            for f in facts {
                out.push_str("- ");
                out.push_str(&f);
                out.push('\n');
            }
        }
        if !dirs.is_empty() {
            out.push_str("USER RULES:\n");
            for d in dirs.iter().take(6) {
                out.push_str("- ");
                out.push_str(d);
                out.push('\n');
            }
        }
        if !recent_eps.is_empty() {
            out.push_str("RECENT MEMORY:\n");
            for ep in recent_eps {
                out.push_str("- ");
                out.push_str(&ep);
                out.push('\n');
            }
        }
        truncate_text(out.trim(), 950)
    }

    /// Hybrid RAG recall (`Gemini Embedding 2` 768d cosine + local bilingual BM25 RRF) across
    /// Novcept Brain facts, playbooks, episodes, and optional read-only Markdown/Obsidian vault.
    pub async fn live_recall_memory(&self, query: &str) -> String {
        let q = query.trim();
        if q.is_empty() {
            return "error: empty memory query".into();
        }
        let should_embed = self.brain.lock().should_run_semantic_query();
        let sys1 = self.sys1.lock().clone();
        let emb_res = if should_embed {
            sys1.embed_query(q, Duration::from_millis(2200))
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        let (hits, matched_facts) = {
            let b = self.brain.lock();
            let q_vec = emb_res.as_ref().map(|e| (e.model.as_str(), e.values.as_slice()));
            let hits = b.retrieve_hybrid(q, q_vec, 6, 0);
            let q_low = q.to_ascii_lowercase();
            let words: Vec<&str> = q_low.split_whitespace().filter(|w| w.len() >= 3).collect();
            let matched_facts: Vec<String> = b
                .facts
                .iter()
                .filter(|f| {
                    let fl = f.to_ascii_lowercase();
                    fl.contains(&q_low) || words.iter().any(|w| fl.contains(w))
                })
                .take(5)
                .cloned()
                .collect();
            (hits, matched_facts)
        };

        let mut lines = Vec::new();
        for f in matched_facts {
            lines.push(format!("[Fact] {f}"));
        }
        for h in hits {
            lines.push(format!("[{}] {}", h.source, h.text));
        }
        if lines.is_empty() {
            format!("No matching memory found for `{q}`.")
        } else {
            lines.join("\n")
        }
    }

    /// Saves a completed Live Mode action/exchange to `DesktopBrain` and embeds it asynchronously
    /// with `gemini-embedding-2` (768d) in the background so it is never lost after `slidingWindow`.
    pub fn live_record_episode(&self, app: &str, goal: &str, outcome: &str) {
        let ep_id_opt = self
            .brain
            .lock()
            .record_episode_checked(app, goal, outcome, true);
        let Some(ep_id) = ep_id_opt else {
            return;
        };
        self.sync_brain_state();

        let brain_bg = Arc::clone(&self.brain);
        let dirs_bg = Arc::clone(&self.directives);
        let state_bg = self.state.clone();
        let sys1_bg = self.sys1.lock().clone();
        let app_owned = app.to_string();
        let doc_text = format!("{goal} -> {outcome}");
        tokio::spawn(async move {
            if let Ok(Some(emb)) = sys1_bg.embed_document(&app_owned, &doc_text).await {
                let summary_opt = {
                    let mut b = brain_bg.lock();
                    if b.attach_episode_embedding(&ep_id, &emb.model, emb.values) {
                        let d = dirs_bg.lock().clone();
                        Some(b.summary(&d))
                    } else {
                        None
                    }
                };
                if let Some(sum) = summary_opt {
                    state_bg.update(|s| s.brain = sum);
                }
            }
        });
    }

    /// Generates and plays a 60 FPS `InkMotion` chalkboard animation directly on screen using
    /// the warm Antigravity/configured provider session (exact same quality as normal `Animate`).
    pub async fn live_play_animation(
        &self,
        prompt: &str,
        x: Option<i32>,
        y: Option<i32>,
        duration_ms: u64,
    ) -> String {
        let step_t0 = Instant::now();
        let screen = primary_screen_rect();
        let ax = x.unwrap_or(screen.left + screen.width / 2);
        let ay = y.unwrap_or(screen.top + screen.height / 2);
        let card_id = "ink_motion_card".to_string();

        let placeholder = ScreenAnnotation {
            id: card_id.clone(),
            kind: "animation".into(),
            x: ax,
            y: ay,
            x2: ax,
            y2: ay,
            w: 400,
            h: 260,
            text: String::new(),
            color: "#f5f7ff".into(),
            font_size: 18.0,
            bg_color: "dark".into(),
            border_radius: 20.0,
            padding: 16.0,
            anchor: "center".into(),
            duration_ms: 45_000,
            motion: Some(InkMotion::being_made()),
        };
        self.state.update(|s| {
            if s.live_mode_active {
                s.live_bg_active = true;
                s.live_bg_status = format!("Animating: {}", truncate_text(prompt, 30));
            }
        });
        emit_annotation(Some(placeholder), false);

        let mut side_cfg = self.cfg.lock().clone();
        if side_cfg.model_effort == ModelEffort::Off {
            side_cfg.model_effort = ModelEffort::Low;
        }
        let mut parsed: Option<InkMotion> = None;
        let mut last_err = String::new();
        for attempt in 0..2 {
            let side_prompt = if attempt == 0 {
                format!(
                    "TEMPORARY SIDE TASK (reply ONLY with raw InkMotion JSON for this turn; return to normal desktop agent JSON on the next turn):\n{ANIMATION_WRITER_PROMPT}\n\nUser request: {prompt}\nWrite the InkMotion JSON now."
                )
            } else {
                format!(
                    "TEMPORARY SIDE TASK (reply ONLY with raw InkMotion JSON):\nUser request: {prompt}\nPrevious output failed ({last_err}). Return ONLY compact raw valid JSON matching the InkMotion schema — no markdown fences, no commentary."
                )
            };
            let side_res = tokio::time::timeout(
                Duration::from_secs(36),
                self.engine.prompt_isolated_side_turn(
                    &side_cfg,
                    ANIMATION_WRITER_PROMPT,
                    &side_prompt,
                ),
            )
            .await;
            match side_res {
                Ok(Ok(raw)) => {
                    if let Some(m) = InkMotion::parse_json(&raw) {
                        parsed = Some(m);
                        break;
                    } else {
                        last_err = format!("invalid JSON: {}", truncate_text(raw.trim(), 90));
                    }
                }
                Ok(Err(e)) => {
                    last_err = format!("provider error: {}", truncate_text(&format!("{e:#}"), 90));
                }
                Err(_) => {
                    last_err = "timed out after 36s".into();
                }
            }
        }
        let elapsed = step_t0.elapsed().as_millis() as u64;

        if let Some(motion) = parsed {
            let title_desc = if motion.title.trim().is_empty() {
                truncate_text(prompt, 40)
            } else {
                motion.title.clone()
            };
            let live_ann = ScreenAnnotation {
                id: card_id,
                kind: "animation".into(),
                x: ax,
                y: ay,
                x2: ax,
                y2: ay,
                w: motion.width as i32,
                h: motion.height as i32,
                text: title_desc.clone(),
                color: "#f5f7ff".into(),
                font_size: 18.0,
                bg_color: "dark".into(),
                border_radius: 20.0,
                padding: 16.0,
                anchor: "center".into(),
                duration_ms: duration_ms.clamp(8_000, 180_000),
                motion: Some(motion),
            };
            emit_annotation(Some(live_ann), false);
            self.state.update(|s| {
                s.live_bg_active = false;
                s.live_bg_status.clear();
            });
            let desc = format!("Playing 60 FPS animation \"{title_desc}\"");
            self.state.push_step("Live · Animate", desc.clone(), elapsed);
            self.live_record_episode("overlay", &format!("animate: {prompt}"), &desc);
            desc
        } else {
            emit_annotation(None, true);
            self.state.update(|s| {
                s.live_bg_active = false;
                s.live_bg_status.clear();
            });
            let desc = format!("Animation generation failed ({last_err})");
            self.state.push_step("Live · Animate Error", desc.clone(), elapsed);
            desc
        }
    }

    /// Immediately cancels any running background Antigravity task delegated from Live Mode.
    pub fn live_cancel_deep_task(&self) -> bool {
        let was_running = self.in_progress_goal.lock().is_some() || self.state.read().live_bg_active;
        self.task_cancel.store(true, Ordering::SeqCst);
        self.pending_steering.lock().clear();
        self.state.update(|s| {
            s.live_bg_active = false;
            s.live_bg_status.clear();
            if s.live_mode_active {
                s.phase = IslandPhase::Listening;
                s.status_line = "Live · Stopped background task".into();
            }
        });
        was_running
    }

    /// Returns `(is_running, human_status)` for any background Antigravity task delegated from Live Mode.
    pub fn live_deep_task_status(&self) -> (bool, String) {
        let snap = self.state.read();
        let in_prog = self.in_progress_goal.lock().as_ref().map(|(_, g)| g.clone());
        if snap.live_bg_active || in_prog.is_some() {
            let goal_txt = in_prog.unwrap_or_default();
            let detail = if !snap.live_bg_status.trim().is_empty() {
                snap.live_bg_status.clone()
            } else if !snap.status_line.trim().is_empty() {
                snap.status_line.clone()
            } else {
                format!("Working on {goal_txt}")
            };
            (true, detail)
        } else {
            (false, "Idle — no background task is running.".into())
        }
    }

    /// Steers a currently running background task mid-flight without cancelling it.
    pub fn live_steer_deep_task(&self, instruction: String) -> bool {
        let trimmed = instruction.trim().to_string();
        if trimmed.is_empty() {
            return false;
        }
        let running = self.in_progress_goal.lock().is_some() || self.state.read().live_bg_active;
        if !running {
            return false;
        }
        self.pending_steering.lock().push(trimmed.clone());
        self.state.update(|s| {
            if s.live_mode_active && s.live_bg_active {
                s.live_bg_status = format!("Updated: {}", truncate_text(&trimmed, 26));
            }
        });
        true
    }

    /// Runs a complex or high-precision task through Novcept's active configured AI provider
    /// (Antigravity, Gemini Direct Pool, Claude, OpenAI, Ollama, etc.), mirroring clean unified
    /// status into the Notch. NEVER emits a fake 2ms `Completed` when another task is already
    /// running (`replace_running == false` cleanly steers the active task instead!).
    pub async fn live_run_deep_task(
        &self,
        goal: String,
        target_hwnd: isize,
        replace_running: bool,
    ) -> LiveDeepTaskResult {
        if !replace_running && self.in_progress_goal.lock().is_some() {
            // CRITICAL FIX: never call `execute_goal_with_hint` while another task holds
            // `in_progress_goal` — doing so used to return in 1ms and emit a FAKE `COMPLETED`
            // containing Live's own last spoken sentence! Steer the running task cleanly instead.
            self.live_steer_deep_task(goal.clone());
            return LiveDeepTaskResult::Steered(goal);
        }

        if replace_running && self.in_progress_goal.lock().is_some() {
            self.task_cancel.store(true, Ordering::SeqCst);
            self.pending_steering.lock().clear();
            // Wait briefly for the previous run to yield its lock cleanly.
            for _ in 0..25 {
                if self.in_progress_goal.lock().is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        }

        let prev_history_len = self.state.read().history.len();
        let prev_last_sig = self
            .state
            .read()
            .history
            .last()
            .map(|r| (r.goal.clone(), r.answer_text.clone(), r.duration_ms));
        let initial_caption = truncate_text(&goal, 34);
        self.state.update(|s| {
            if s.live_mode_active {
                s.live_bg_active = true;
                s.live_bg_status = initial_caption.clone();
            }
        });

        let mirror_done = Arc::new(AtomicBool::new(false));
        let mirror_flag = Arc::clone(&mirror_done);
        let mirror_state = self.state.clone();
        let mirror_task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(160));
            while !mirror_flag.load(Ordering::Acquire) {
                tick.tick().await;
                mirror_state.update(|s| {
                    if !s.live_mode_active || !s.live_bg_active {
                        return;
                    }
                    let st = s.status_line.trim();
                    if !st.is_empty()
                        && !st.starts_with("Live")
                        && !st.eq_ignore_ascii_case("Ready")
                    {
                        s.live_bg_status = truncate_text(st, 34);
                    }
                    if s.phase == IslandPhase::Working {
                        s.phase = IslandPhase::Listening;
                    }
                });
            }
        });

        let hint = Some(
            "Delegated from Novcept Live Mode: execute autonomously to full completion (dismiss ads/popups, scroll, use UIA/Jev, or multi-step planning as needed) without asking unnecessary confirmation. PAINT RULE: for Paint drawing/coloring requests, draw directly inside Paint using Paint tools and DrawStrokes — NEVER cheat by generating a PNG with Python and pasting it into Paint unless the user explicitly asks for Python/image generation! TYPING RULE: whenever typing multi-line/multi-chunk text or typing tests (like Monkeytype), ALWAYS include a trailing space after the last word of each chunk so the next chunk never glues onto the previous word."
                .to_string(),
        );
        self.execute_goal_with_hint(goal.clone(), target_hwnd, hint)
            .await;

        mirror_done.store(true, Ordering::Release);
        mirror_task.abort();
        self.sync_api_quota_state();

        let snap_after = self.state.read();
        // 1) If a Send / Confirm (`Deny / Allow`) gate paused execution, keep the Apple card visible!
        if let Some(pending) = snap_after.pending_confirmation {
            self.state.update(|s| {
                s.live_bg_active = false;
                s.live_bg_status.clear();
            });
            return LiveDeepTaskResult::NeedsConfirmation(pending.reason);
        }

        // 2) Extract ONLY the genuine result written by THIS completed run (never Live's own speech!).
        // CRITICAL: `s.history` pushes newest records to the END (and caps length at 12), so we
        // MUST read `.last()` and compare against `prev_last_sig` (not `.first()` or len-only!).
        let latest_rec = snap_after.history.last();
        let history_advanced = snap_after.history.len() > prev_history_len
            || latest_rec.map(|r| (r.goal.clone(), r.answer_text.clone(), r.duration_ms))
                != prev_last_sig;
        let real_summary = if history_advanced {
            latest_rec.map(|r| r.answer_text.clone()).unwrap_or_default()
        } else {
            snap_after.answer_text.clone()
        };
        let clean_summary = if real_summary.trim().is_empty() {
            format!("Completed deep task: {goal}")
        } else {
            real_summary
        };
        let show_reader = is_long_readable_answer(&clean_summary);

        self.state.update(|s| {
            s.live_bg_active = false;
            s.live_bg_status.clear();
            if s.live_mode_active {
                if show_reader {
                    // Open the 552px scrollable Reader Card right inside Live Mode while voice stays live!
                    s.phase = IslandPhase::Answer;
                    s.answer_text = clean_summary.clone();
                    s.status_line = "Novcept".into();
                } else {
                    s.phase = IslandPhase::Listening;
                    s.status_line = "Live · Done ✓".into();
                }
            }
        });

        LiveDeepTaskResult::Completed {
            summary: clean_summary,
            show_reader_card: show_reader,
        }
    }

    /// Queries Novcept's precision multimodal smart brain (`ask_smart_brain` from Live Mode)
    /// through the shared sequential `ApiQuotaPool` (`Hydrogen (LOW) -> Helium (LOW) -> Flash-Lite`)
    /// so every single call respects sequential key order, `thinkingConfig`, 503 cooldown, and
    /// `api_quota.json` tracking (zero untracked/leaked Helium calls!).
    pub async fn live_query_smart_brain(
        &self,
        question: &str,
        depth: &str,
        include_screen: bool,
    ) -> Result<(String, String)> {
        let cfg_snap = self.cfg.lock().clone();
        let shield = cfg_snap.privacy_shield;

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
            .map_err(|e| anyhow!("screen capture join failed: {e}"))??;
            Some(base64::engine::general_purpose::STANDARD.encode(&bytes))
        } else {
            None
        };

        let sys_prompt = "You are Novcept's precision visual reasoning brain assisting a real-time voice agent.\n\
             Answer the question accurately and concisely (1–3 short sentences, or exact option/number/fix).\n\
             If reading a multiple-choice question, quiz, math problem, code error, or table on screen, verify every digit/symbol carefully before answering. Never guess when clearly unreadable.";
        let user_prompt = format!("Question: {question}");

        let is_deep = depth.trim().eq_ignore_ascii_case("deep");
        let primary_tier = if is_deep {
            ApiTier::SmartDirect
        } else {
            ApiTier::FastWorkhorse
        };

        let res = match self
            .engine
            .try_direct_gemini_tier(
                &cfg_snap,
                primary_tier,
                sys_prompt,
                &user_prompt,
                jpeg_b64.as_deref(),
            )
            .await
        {
            Ok(Some((ans, model))) => Ok((ans, model)),
            Ok(None) | Err(_) if is_deep => {
                // SmartDirect exhausted/overloaded -> fall back seamlessly to pooled Flash-Lite!
                match self
                    .engine
                    .try_direct_gemini_tier(
                        &cfg_snap,
                        ApiTier::FastWorkhorse,
                        sys_prompt,
                        &user_prompt,
                        jpeg_b64.as_deref(),
                    )
                    .await
                {
                    Ok(Some((ans, model))) => Ok((ans, model)),
                    Ok(None) => Err(anyhow!("All Gemini API keys are currently at quota/RPM limit")),
                    Err(e) => Err(e),
                }
            }
            Ok(None) => Err(anyhow!("All Gemini API keys are currently at quota/RPM limit")),
            Err(e) => Err(e),
        };
        self.sync_api_quota_state();
        res
    }
}

/// Smart DEC-2 post-action verify policy: skips redundant ~890ms network verify when a simple
/// 1-2 action command already produced a locally verified visual diff or UIA target appearance.
fn open_windows_hint_for_hwnd(hwnd: isize) -> String {
    if hwnd != 0 {
        for w in enumerate_open_windows() {
            if w.hwnd == hwnd {
                return format!("{} ({})", w.title, w.process_name);
            }
        }
    }
    "desktop".into()
}

fn should_run_dec2_verify(ctx: &TurnExecContext, deep_goal: bool) -> bool {
    ctx.did_mutate_desktop
        && (!ctx.did_verified_visual_change || deep_goal || ctx.executed_action_count >= 3)
}

/// Returns `true` when `(x, y)` sits outside the monitor's usable work area (i.e. inside the
/// Windows Taskbar strip) AND `target` did not explicitly request Start / Taskbar / Windows Search.
fn is_taskbar_coordinate_blocked(target: &str, x: i32, y: i32, work_area: ScreenRect) -> bool {
    if work_area.is_empty() {
        return false;
    }
    let inside_work = x >= work_area.left
        && x < work_area.right()
        && y >= work_area.top
        && y < work_area.bottom();
    if inside_work {
        return false;
    }
    let t = target.to_ascii_lowercase();
    let explicit_taskbar = t.contains("taskbar")
        || t.contains("görev çubuğ")
        || t.contains("start")
        || t.contains("başlat")
        || t.contains("windows search")
        || t.contains("tray");
    !explicit_taskbar
}

#[cfg(test)]
mod v06d_tests {
    use super::*;
    use crate::routing::goal_is_quick_fast_api_candidate;

    #[test]
    fn taskbar_guard_blocks_stray_search_clicks_but_allows_explicit_taskbar() {
        let work = ScreenRect::new(0, 0, 1920, 1032);
        // Taskbar Search button at (763, 1056) MUST be blocked for browser/app search targets!
        assert!(is_taskbar_coordinate_blocked("YouTube search bar", 763, 1056, work));
        assert!(is_taskbar_coordinate_blocked("Search", 763, 1056, work));
        // Inside normal app area is always allowed
        assert!(!is_taskbar_coordinate_blocked("YouTube search bar", 640, 110, work));
        // Explicit Start / Taskbar requests remain allowed
        assert!(!is_taskbar_coordinate_blocked("Windows Search on taskbar", 763, 1056, work));
        assert!(!is_taskbar_coordinate_blocked("Başlat menyusu", 24, 1056, work));
    }

    #[test]
    fn affirmative_and_cancel_overrides_work_multilingually() {
        assert!(is_affirmative_override("heç nə olmaz göndər"));
        assert!(is_affirmative_override("Bəli, qəbul edirəm"));
        assert!(is_affirmative_override("yes, go ahead"));
        assert!(is_affirmative_override("evet onayla"));
        assert!(!is_affirmative_override("Notepad aç və salam yaz"));

        assert!(is_cancel_reply("xeyr"));
        assert!(is_cancel_reply("cancel"));
        assert!(is_cancel_reply("dayan"));
        assert!(!is_cancel_reply("göndər"));
    }

    #[test]
    fn deep_execution_guard_distinguishes_research_and_simple_commands() {
        assert!(goal_needs_deep_execution("Google-da AI haqqında araşdır"));
        assert!(goal_needs_deep_execution("mənə 3D silah modeli tap"));
        assert!(goal_needs_deep_execution("2048 aç və oyna"));
        assert!(goal_needs_deep_execution("Onu düzənlə bir dənə"));
        assert!(!goal_needs_deep_execution("Notepad aç"));
        assert!(!goal_needs_deep_execution("Bu tabı bağla"));
        assert!(!goal_needs_deep_execution("Videonu dayandır"));
    }

    #[test]
    fn redirected_goal_prompt_and_smart_verify_skip_work() {
        let prompt = build_turn_prompt(
            "yox, WhatsApp-dan elə",
            Some("Nazimə mesaj yaz ki, saat 6-da görüşək"),
            Some("Setup-sız velum.exe tətbiqini ekranda aç"),
            Some("Azerbaijani"),
            ActionMode::Act,
            &[],
            "",
            "PERSISTENT CONVERSATION MEMORY (across restarts):\n- User: \"salam\" -> Novcept: \"Salam!\"\n",
            &[],
            &[],
            None,
            Some((840, 310)),
            true,
            ScreenRect::new(0, 0, 1280, 720),
            None,
            None,
            0,
            true,
            "",
        );
        assert!(prompt.contains("REDIRECTED IN-PROGRESS GOAL:"));
        assert!(prompt.contains("ACTIVE MISSION (OVERARCHING GOAL):"));
        assert!(prompt.contains("PREFERRED REPLY LANGUAGE: Azerbaijani"));
        assert!(prompt.contains("PERSISTENT CONVERSATION MEMORY"));
        assert!(prompt.contains("Nazimə mesaj yaz"));
        assert!(prompt.contains("USER CURSOR: (840,310)"));
        assert!(prompt.contains("UIPI WARNING:"));
        assert!(!goal_needs_pre_turn_dec2("Operada Bitcoin price USD axtar"));
        assert!(!goal_needs_pre_turn_dec2("Biraz aşağıda."));
        assert!(goal_needs_pre_turn_dec2("yuxarı scroll elə"));
        assert!(goal_looks_like_short_followup("Onu bağlayasan bəlkə."));
        assert!(goal_looks_like_short_followup("Biraz aşağıda."));
        assert!(!goal_looks_like_short_followup("Discordu aç və dostuma salam yaz"));
        assert!(goal_needs_pre_turn_dec2("Nazimə mesaj göndər"));
        assert!(goal_looks_like_memory_query("Bayaq hesab makinesində nə etmişdik?"));
        assert!(!goal_looks_like_memory_query("Operanı sol yarıya qoy"));

        let mut ctx = TurnExecContext {
            win_rect: ScreenRect::new(0, 0, 1280, 720),
            uia_snap: None,
            target_hwnd: 0,
            shield_on: true,
            sys1: SystemOneEngine {
                gemini: None,
                embedder: None,
                jev: None,
            },
            focus_restored: true,
            did_mutate_desktop: true,
            did_non_setup_action: true,
            did_verified_visual_change: true,
            executed_action_count: 2,
            feedback_lines: Vec::new(),
            last_no_effect: None,
            requested_screenshot: None,
            needs_visual_verify: false,
            pre_llm_at: Instant::now(),
            pre_llm_fg: None,
            pre_llm_thumb: None,
            stale_checked: false,
            approved_destructive: false,
        };
        // Verified 2-step reactive action on non-deep goal skips redundant DEC-2 network verify!
        assert!(!should_run_dec2_verify(&ctx, false));
        // Deep goal still runs verify.
        assert!(should_run_dec2_verify(&ctx, true));
        // 3+ actions still runs verify.
        ctx.executed_action_count = 3;
        assert!(should_run_dec2_verify(&ctx, false));

        // v0.7.2: ~80% Turn-1 Fast API routing & honest provider formatting
        assert!(goal_is_quick_fast_api_candidate("whatsapda ozume salam yaz"));
        assert!(goal_is_quick_fast_api_candidate("operada enes baturun en populyar videosunu tap"));
        assert!(!goal_is_quick_fast_api_candidate("openrouterda yeni hesab ac ve api key yarat"));
        assert!(!goal_is_quick_fast_api_candidate("powershell admin terminalda bunu yoxla"));
        assert_eq!(
            format_used_providers(&[
                "Gemini API · gemini-3.1-flash-lite-preview".into(),
                "Antigravity · gemini-helium".into(),
            ])
            .as_deref(),
            Some("Gemini API · gemini-3.1-flash-lite-preview → Antigravity · gemini-helium")
        );
    }
}
