use crate::providers::resolve_provider_cli;
use anyhow::{Context, Result, anyhow, bail};
use jarvis_core::{ModelEffort, ModelOption, ProviderKind};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Backwards-compatible alias for [`AcpClient`].
pub type AntigravityAcp = AcpClient;

/// Resolves the `agy` executable from `PATH` or `%LOCALAPPDATA%\agy\bin\agy.exe`
/// (with common Windows per-user shim locations as secondary fallbacks).
pub fn resolve_agy_executable() -> Option<PathBuf> {
    resolve_provider_cli(ProviderKind::Antigravity)
}

fn clean_acp_env() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars()
        .filter(|(k, _)| {
            let u = k.to_ascii_uppercase();
            !(u == "GEMINI_HOME"
                || u.starts_with("AGY_ACP_")
                || u.starts_with("AGY_CLI_FORCE")
                || u.starts_with("ANTIGRAVITY_")
                || u == "SSH_CONNECTION"
                || u == "BROWSER"
                || u == "ELECTRON_RUN_AS_NODE")
        })
        .collect();
    env.insert("NO_COLOR".into(), "1".into());
    env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());
    env
}

fn build_acp_command(exe: &Path) -> Command {
    let ext = exe
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if cfg!(windows) && matches!(ext.as_str(), "cmd" | "bat") {
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/C").arg(exe).arg("acp");
        cmd
    } else {
        let mut cmd = Command::new(exe);
        cmd.arg("acp");
        cmd
    }
}

/// Persistent warm JSON-RPC 2.0 ACP client supporting:
/// - `Antigravity` (`agy acp` + `authenticate: oauth-personal`)
/// - `OpenCode` (`opencode acp`)
/// - `Cursor` (`cursor-agent acp`)
///
/// Keeps the subprocess and active ACP `sessionId` warm across turns, while strictly
/// auto-rejecting any server-initiated local tool permission requests so YourJarvis
/// remains the sole desktop executor.
pub struct AcpClient {
    kind: ProviderKind,
    cwd: PathBuf,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    session_streams: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<String>>>>,
    next_id: AtomicU64,
    inflight_prompt_id: Arc<AtomicU64>,
    prompt_done_notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    active_session_id: Arc<Mutex<Option<String>>>,
    session_sys_prompt_sent: Arc<AtomicBool>,
    effort_config_id: Arc<Mutex<Option<String>>>,
    current_model: Arc<Mutex<Option<String>>>,
    current_effort: Arc<Mutex<Option<ModelEffort>>>,
    discovered_models: Arc<Mutex<Vec<ModelOption>>>,
    supports_sys_prompt_append: bool,
    supports_image: bool,
}

impl AcpClient {
    /// Returns `true` if `kind` speaks JSON-RPC 2.0 ACP (`Antigravity`, `OpenCode`, `Cursor`).
    pub fn supports_acp(kind: ProviderKind) -> bool {
        matches!(
            kind,
            ProviderKind::Antigravity | ProviderKind::OpenCode | ProviderKind::Cursor
        )
    }

    /// Returns `true` if `agy.exe` is installed and resolvable on this machine.
    pub fn is_available() -> bool {
        Self::is_available_for(ProviderKind::Antigravity)
    }

    /// Returns `true` if `kind` supports ACP and its CLI binary is installed on this machine.
    pub fn is_available_for(kind: ProviderKind) -> bool {
        Self::supports_acp(kind) && resolve_provider_cli(kind).is_some()
    }

    /// Returns the `ProviderKind` this warm ACP connection serves.
    pub fn kind(&self) -> ProviderKind {
        self.kind
    }

    /// Spawns `agy.exe acp`, runs the JSON-RPC `initialize` + `authenticate` handshake,
    /// and starts the background stdout dispatcher.
    pub async fn connect() -> Result<Self> {
        Self::connect_for(ProviderKind::Antigravity).await
    }

    /// Spawns `<cli> acp` for `Antigravity`, `OpenCode`, or `Cursor`, completes the JSON-RPC 2.0
    /// `initialize` (and `authenticate` for Antigravity) handshake, and starts the stdout reader.
    pub async fn connect_for(kind: ProviderKind) -> Result<Self> {
        if !Self::supports_acp(kind) {
            bail!(
                "{} does not support ACP (supported: Antigravity, OpenCode, Cursor)",
                kind.display_name()
            );
        }

        let exe = resolve_provider_cli(kind).ok_or_else(|| match kind {
            ProviderKind::Antigravity => {
                anyhow!("Antigravity CLI (`agy.exe`) not found in PATH or %LOCALAPPDATA%\\agy\\bin")
            }
            ProviderKind::OpenCode => {
                anyhow!("OpenCode CLI (`opencode`) not found in PATH or standard install folders")
            }
            ProviderKind::Cursor => {
                anyhow!("Cursor CLI (`cursor-agent`) not found in PATH or standard install folders")
            }
            _ => anyhow!("{} CLI not found", kind.display_name()),
        })?;

        let cwd = std::env::temp_dir().join(format!("yourjarvis-acp-{}", kind.id()));
        let _ = std::fs::create_dir_all(&cwd);

        let mut cmd = build_acp_command(&exe);
        cmd.current_dir(&cwd)
            .env_clear()
            .envs(clean_acp_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "failed to spawn `{}` acp for {}",
                exe.display(),
                kind.display_name()
            )
        })?;

        let stdin = Arc::new(Mutex::new(
            child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("failed to capture {} acp stdin", kind.display_name()))?,
        ));
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("failed to capture {} acp stdout", kind.display_name()))?;

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let session_streams: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<String>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let inflight_prompt_id = Arc::new(AtomicU64::new(0));
        let prompt_done_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));
        let active_session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let pending_bg = Arc::clone(&pending);
        let streams_bg = Arc::clone(&session_streams);
        let active_sid_bg = Arc::clone(&active_session_id);
        let stdin_bg = Arc::clone(&stdin);
        let inflight_bg = Arc::clone(&inflight_prompt_id);
        let notify_bg = Arc::clone(&prompt_done_notify);
        let alive_bg = Arc::clone(&alive);
        let provider_name = kind.display_name();

        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                // 1. Server -> client JSON-RPC request: auto-reject permissions cleanly so the ACP
                //    agent never invokes shell or filesystem tools behind YourJarvis's back.
                if let (Some(req_id), Some(method)) = (
                    msg.get("id"),
                    msg.get("method").and_then(|m| m.as_str()),
                ) {
                    let resp = if method == "session/request_permission" {
                        let reject_option = msg
                            .pointer("/params/options")
                            .and_then(|o| o.as_array())
                            .and_then(|arr| {
                                arr.iter()
                                    .find(|opt| {
                                        opt.get("kind").and_then(|k| k.as_str())
                                            == Some("reject_once")
                                    })
                                    .and_then(|opt| opt.get("optionId").and_then(|v| v.as_str()))
                            });
                        let result = if let Some(opt_id) = reject_option {
                            json!({ "outcome": { "outcome": "selected", "optionId": opt_id } })
                        } else {
                            json!({ "outcome": { "outcome": "cancelled" } })
                        };
                        json!({ "jsonrpc": "2.0", "id": req_id, "result": result })
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": { "code": -32601, "message": format!("Unsupported client method: {method}") }
                        })
                    };
                    let mut guard = stdin_bg.lock().await;
                    let _ = guard.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = guard.flush().await;
                    continue;
                }

                // 2. JSON-RPC response to one of our outgoing requests.
                if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                    if inflight_bg
                        .compare_exchange(id, 0, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        notify_bg.notify_waiters();
                    }
                    if let Some(tx) = pending_bg.lock().await.remove(&id) {
                        if let Some(err) = msg.get("error") {
                            let emsg = err
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("ACP error");
                            let err_name = err
                                .pointer("/data/errorName")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let full = if err_name.is_empty() {
                                emsg.to_string()
                            } else {
                                format!("{emsg} [{err_name}]")
                            };
                            let _ = tx.send(Err(anyhow!("{full}")));
                        } else {
                            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                    continue;
                }

                // 3. Server -> client streaming notification (`session/update`).
                if msg.get("method").and_then(|m| m.as_str()) == Some("session/update") {
                    let update = msg.pointer("/params/update").or_else(|| msg.get("params"));
                    let msg_sid = msg
                        .pointer("/params/sessionId")
                        .or_else(|| msg.pointer("/params/update/sessionId"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());

                    if let Some(upd) = update {
                        let kind_str = upd
                            .get("sessionUpdate")
                            .or_else(|| upd.get("type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if kind_str == "agent_message_chunk" {
                            let text = extract_update_text(upd);
                            if !text.is_empty() {
                                let target_sid = match msg_sid {
                                    Some(s) => Some(s),
                                    None => active_sid_bg.lock().await.clone(),
                                };
                                if let Some(sid) = target_sid
                                    && let Some(tx) = streams_bg.lock().await.get(&sid)
                                {
                                    let _ = tx.send(text);
                                }
                            }
                        }
                    }
                }
            }

            // Reader exited: fail all pending callers cleanly.
            alive_bg.store(false, Ordering::SeqCst);
            inflight_bg.store(0, Ordering::SeqCst);
            notify_bg.notify_waiters();
            let mut guard = pending_bg.lock().await;
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(anyhow!("{provider_name} ACP process exited")));
            }
        });

        let mut client = Self {
            kind,
            cwd,
            stdin,
            pending,
            session_streams,
            next_id: AtomicU64::new(1),
            inflight_prompt_id,
            prompt_done_notify,
            alive,
            child: Arc::new(Mutex::new(Some(child))),
            active_session_id,
            session_sys_prompt_sent: Arc::new(AtomicBool::new(false)),
            effort_config_id: Arc::new(Mutex::new(None)),
            current_model: Arc::new(Mutex::new(None)),
            current_effort: Arc::new(Mutex::new(None)),
            discovered_models: Arc::new(Mutex::new(Vec::new())),
            supports_sys_prompt_append: false,
            supports_image: true,
        };

        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false }
                    },
                    "clientInfo": {
                        "name": "YourJarvis",
                        "version": "0.6.0"
                    }
                }),
                Duration::from_secs(15),
                false,
            )
            .await
            .with_context(|| format!("{} ACP initialize failed", kind.display_name()))?;

        client.supports_sys_prompt_append = kind == ProviderKind::Antigravity
            && init
                .pointer("/agentCapabilities/_meta/antigravity/systemPrompt/append")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

        client.supports_image = init
            .pointer("/agentCapabilities/promptCapabilities/image")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        if kind == ProviderKind::Antigravity {
            client
                .request(
                    "authenticate",
                    json!({ "methodId": "oauth-personal" }),
                    Duration::from_secs(15),
                    false,
                )
                .await
                .context("Antigravity ACP authenticate failed — run `agy login`")?;
        }

        tracing::info!(
            provider = %kind.id(),
            sys_prompt_append = client.supports_sys_prompt_append,
            supports_image = client.supports_image,
            "ACP warm connection ready"
        );
        Ok(client)
    }

    /// Checks whether the underlying ACP subprocess is still running.
    pub async fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        let mut guard = self.child.lock().await;
        match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Returns any live models advertised by the connected ACP server during `session/new`.
    pub async fn discovered_models(&self) -> Vec<ModelOption> {
        self.discovered_models.lock().await.clone()
    }

    /// Pre-warms an active ACP session (`session/new` + `session/set_model` + effort config)
    /// ahead of Turn 1 so the user's first command never pays session-creation cold-boot latency.
    pub async fn prewarm_session(
        &self,
        system_prompt: &str,
        model: &str,
        effort: ModelEffort,
    ) -> Result<()> {
        if let Some(sid) = self.active_session_id.lock().await.clone() {
            self.sync_model_and_effort_if_changed(&sid, model, effort)
                .await;
            return Ok(());
        }
        let _ = self.create_session(system_prompt, model, effort).await?;
        Ok(())
    }

    /// Updates model/effort immediately on the warm active session (if any) without reconnecting.
    pub async fn update_model_and_effort(&self, model: &str, effort: ModelEffort) {
        if let Some(sid) = self.active_session_id.lock().await.clone() {
            self.sync_model_and_effort_if_changed(&sid, model, effort)
                .await;
        }
    }

    /// Cancels any active ACP session and clears the cached `sessionId` so the next turn
    /// starts from a clean slate.
    pub async fn reset_session(&self) {
        let prev_sid = self.active_session_id.lock().await.take();
        self.session_sys_prompt_sent.store(false, Ordering::SeqCst);
        *self.current_model.lock().await = None;
        *self.current_effort.lock().await = None;
        self.inflight_prompt_id.store(0, Ordering::SeqCst);
        self.prompt_done_notify.notify_waiters();

        if let Some(sid) = prev_sid {
            self.session_streams.lock().await.remove(&sid);
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                self.notify("session/cancel", json!({ "sessionId": sid })),
            )
            .await;
        }
    }

    /// Sends one multimodal/text turn over the warm ACP session and returns the complete
    /// streamed assistant response.
    pub async fn prompt_turn(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
        new_session: bool,
        model: &str,
        effort: ModelEffort,
    ) -> Result<String> {
        self.prompt_turn_streaming(
            system_prompt,
            user_prompt,
            jpeg_b64,
            new_session,
            model,
            effort,
            None,
        )
        .await
    }

    /// Sends one multimodal/text turn over the warm ACP session while optionally forwarding
    /// every streamed text chunk live to `chunk_tx` for zero-wait incremental action execution.
    #[allow(clippy::too_many_arguments)]
    pub async fn prompt_turn_streaming(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
        new_session: bool,
        model: &str,
        effort: ModelEffort,
        chunk_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<String> {
        let mut force_new = new_session;
        if !force_new && self.inflight_prompt_id.load(Ordering::SeqCst) != 0 {
            let drained = self.wait_for_inflight_drain(Duration::from_millis(750)).await;
            if !drained {
                force_new = true;
            }
        }

        let mut attempts = 0usize;
        loop {
            attempts += 1;
            let need_new = force_new || self.active_session_id.lock().await.is_none();
            let session_id = if need_new {
                if force_new {
                    self.reset_session().await;
                }
                self.create_session(system_prompt, model, effort).await?
            } else {
                let sid = self
                    .active_session_id
                    .lock()
                    .await
                    .clone()
                    .ok_or_else(|| anyhow!("active ACP session missing"))?;
                self.sync_model_and_effort_if_changed(&sid, model, effort)
                    .await;
                sid
            };

            let need_sys_prefix =
                !self.session_sys_prompt_sent.load(Ordering::SeqCst) && !system_prompt.is_empty();
            let prompt_text = if need_sys_prefix {
                self.session_sys_prompt_sent.store(true, Ordering::SeqCst);
                format!("{system_prompt}\n\n{user_prompt}")
            } else {
                user_prompt.to_string()
            };

            let mut blocks = vec![json!({ "type": "text", "text": prompt_text })];
            if self.supports_image
                && let Some(b64) = jpeg_b64
                && !b64.is_empty()
            {
                blocks.push(json!({
                    "type": "image",
                    "mimeType": "image/jpeg",
                    "data": b64
                }));
            }

            let (tx, mut rx) = mpsc::unbounded_channel::<String>();
            self.session_streams
                .lock()
                .await
                .insert(session_id.clone(), tx);

            let fwd = chunk_tx.clone();
            let collector = tokio::spawn(async move {
                let mut collected = String::new();
                while let Some(chunk) = rx.recv().await {
                    collected.push_str(&chunk);
                    if let Some(ref ext) = fwd {
                        let _ = ext.send(chunk);
                    }
                }
                collected
            });

            let timeout = match (effort, jpeg_b64.is_some()) {
                (ModelEffort::Off, false) => Duration::from_secs(26),
                (ModelEffort::Off, true) => Duration::from_secs(34),
                (ModelEffort::Low, false) => Duration::from_secs(34),
                (ModelEffort::Low, true) => Duration::from_secs(42),
                (ModelEffort::Medium, _) => Duration::from_secs(55),
                (ModelEffort::High, _) => Duration::from_secs(75),
            };

            let rpc_res = self
                .request(
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": blocks
                    }),
                    timeout,
                    true,
                )
                .await;

            // Drop the sender so `collector` drains every queued chunk and finishes cleanly.
            self.session_streams.lock().await.remove(&session_id);
            let mut collected = collector.await.unwrap_or_default();

            match rpc_res {
                Ok(val) => {
                    if collected.trim().is_empty()
                        && let Some(fallback) = val
                            .get("text")
                            .or_else(|| val.pointer("/content/text"))
                            .or_else(|| val.pointer("/output/text"))
                            .and_then(|v| v.as_str())
                    {
                        collected = fallback.to_string();
                    }
                    return Ok(collected);
                }
                Err(err) if attempts < 2 && is_session_busy_error(&err) => {
                    tracing::warn!(
                        provider = %self.kind.id(),
                        error = %err,
                        "ACP session busy/cancelling; retrying on fresh session"
                    );
                    force_new = true;
                    self.inflight_prompt_id.store(0, Ordering::SeqCst);
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Runs an isolated one-shot side prompt (e.g. `InkMotion` animation generation) on an
    /// ephemeral ACP `sessionId` over the ALREADY-WARM subprocess, WITHOUT clobbering or
    /// resetting `self.active_session_id` / `self.session_sys_prompt_sent`!
    pub async fn prompt_isolated_side_turn(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        model: &str,
        effort: ModelEffort,
    ) -> Result<String> {
        let mut params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "mcpServers": []
        });
        if self.supports_sys_prompt_append && !system_prompt.is_empty() {
            params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": {
                        "append": system_prompt
                    }
                }
            });
        }
        let sess = self
            .request("session/new", params, Duration::from_secs(18), false)
            .await
            .with_context(|| format!("{} ACP side session/new failed", self.kind.display_name()))?;
        let side_sid = sess
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("{} ACP side session/new returned no sessionId", self.kind.display_name()))?
            .to_string();

        // Configure model/effort on the ephemeral session without mutating primary session state.
        let effective = self.normalize_model_choice(model);
        let base_family = strip_effort_suffix(&effective);
        let inferred_effort = infer_effort_from_model(&effective).unwrap_or(effort);
        let target_model = if self.kind == ProviderKind::Antigravity
            && infer_effort_from_model(&effective).is_none()
            && !base_family.contains("orchestrator")
            && !base_family.eq_ignore_ascii_case("auto")
        {
            format!("{base_family}-{}", inferred_effort.as_str())
        } else {
            effective
        };
        let _ = self
            .request(
                "session/set_model",
                json!({ "sessionId": side_sid, "modelId": target_model }),
                Duration::from_secs(8),
                false,
            )
            .await;
        if let Some(cfg_id) = self.effort_config_id.lock().await.clone() {
            let eff_val = inferred_effort.as_str();
            let _ = self
                .request(
                    "session/set_config_option",
                    json!({ "sessionId": side_sid, "configId": cfg_id, "value": eff_val }),
                    Duration::from_secs(8),
                    false,
                )
                .await;
        }

        let prompt_text = if self.supports_sys_prompt_append && !system_prompt.is_empty() {
            user_prompt.to_string()
        } else if !system_prompt.is_empty() {
            format!("{system_prompt}\n\n{user_prompt}")
        } else {
            user_prompt.to_string()
        };

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        self.session_streams
            .lock()
            .await
            .insert(side_sid.clone(), tx);
        let collector = tokio::spawn(async move {
            let mut collected = String::new();
            while let Some(chunk) = rx.recv().await {
                collected.push_str(&chunk);
            }
            collected
        });

        let rpc_res = self
            .request(
                "session/prompt",
                json!({
                    "sessionId": side_sid,
                    "prompt": [{ "type": "text", "text": prompt_text }]
                }),
                Duration::from_secs(34),
                false,
            )
            .await;

        self.session_streams.lock().await.remove(&side_sid);
        let mut collected = collector.await.unwrap_or_default();

        match rpc_res {
            Ok(val) => {
                if collected.trim().is_empty()
                    && let Some(fallback) = val
                        .get("text")
                        .or_else(|| val.pointer("/content/text"))
                        .or_else(|| val.pointer("/output/text"))
                        .and_then(|v| v.as_str())
                {
                    collected = fallback.to_string();
                }
                Ok(collected)
            }
            Err(err) => Err(err),
        }
    }

    /// Terminates the underlying ACP subprocess cleanly.
    pub async fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
        }
    }

    async fn create_session(
        &self,
        system_prompt: &str,
        model: &str,
        effort: ModelEffort,
    ) -> Result<String> {
        let mut params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "mcpServers": []
        });
        if self.supports_sys_prompt_append && !system_prompt.is_empty() {
            params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": {
                        "append": system_prompt
                    }
                }
            });
        }

        let sess = self
            .request("session/new", params, Duration::from_secs(20), false)
            .await
            .with_context(|| format!("{} ACP session/new failed", self.kind.display_name()))?;
        let sid = sess
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("{} ACP session/new returned no sessionId", self.kind.display_name()))?
            .to_string();

        // Capture any live model catalog advertised by the ACP server.
        let live_models = extract_available_models(&sess);
        if !live_models.is_empty() {
            *self.discovered_models.lock().await = live_models;
        }

        // Discover advertised thought_level / effort config ID if present.
        let discovered_effort = sess
            .get("configOptions")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter().find_map(|opt| {
                    let cat = opt.get("category").and_then(|c| c.as_str()).unwrap_or("");
                    let id = opt.get("id").and_then(|c| c.as_str()).unwrap_or("");
                    if cat == "thought_level" || id.contains("thought") || id.contains("effort") {
                        Some(id.to_string())
                    } else {
                        None
                    }
                })
            });

        *self.effort_config_id.lock().await = match discovered_effort {
            Some(id) => Some(id),
            None if self.kind == ProviderKind::Antigravity => Some("thought_level".to_string()),
            None => None,
        };

        self.apply_model_and_effort(&sid, model, effort, Some(&sess))
            .await;

        *self.active_session_id.lock().await = Some(sid.clone());
        self.session_sys_prompt_sent.store(
            self.supports_sys_prompt_append && !system_prompt.is_empty(),
            Ordering::SeqCst,
        );
        Ok(sid)
    }

    async fn sync_model_and_effort_if_changed(
        &self,
        session_id: &str,
        model: &str,
        effort: ModelEffort,
    ) {
        let normalized = self.normalize_model_choice(model);
        let model_changed = self.current_model.lock().await.as_deref() != Some(normalized.as_str());
        let effort_changed = *self.current_effort.lock().await != Some(effort);
        if model_changed || effort_changed {
            self.apply_model_and_effort(session_id, &normalized, effort, None)
                .await;
        }
    }

    fn normalize_model_choice(&self, model: &str) -> String {
        let trimmed = model.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("auto")
            || trimmed.eq_ignore_ascii_case("default")
        {
            self.kind.default_model().to_string()
        } else {
            trimmed.to_string()
        }
    }

    async fn apply_model_and_effort(
        &self,
        session_id: &str,
        model: &str,
        effort: ModelEffort,
        sess_info: Option<&Value>,
    ) {
        let effective = self.normalize_model_choice(model);
        let base_family = strip_effort_suffix(&effective);
        let inferred_effort = infer_effort_from_model(&effective).unwrap_or(effort);

        // Antigravity ACP expects variant IDs like `"gemini-helium-low"` / `"gemini-4-neon-medium"`,
        // except for `orchestrator` models or already-suffixed IDs.
        let combined_id = if self.kind == ProviderKind::Antigravity
            && infer_effort_from_model(&effective).is_none()
            && !base_family.contains("orchestrator")
            && !base_family.eq_ignore_ascii_case("auto")
        {
            format!("{base_family}-{}", inferred_effort.as_str())
        } else {
            effective.clone()
        };

        let current_in_sess = sess_info
            .and_then(|s| {
                s.pointer("/models/currentModelId")
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        s.get("configOptions")
                            .and_then(|v| v.as_array())
                            .and_then(|arr| {
                                arr.iter().find_map(|opt| {
                                    let cat = opt.get("category").and_then(|c| c.as_str()).unwrap_or("");
                                    let id = opt.get("id").and_then(|c| c.as_str()).unwrap_or("");
                                    if cat == "model" || id == "model" {
                                        opt.get("currentValue").and_then(|c| c.as_str())
                                    } else {
                                        None
                                    }
                                })
                            })
                    })
            })
            .unwrap_or("");

        if !effective.is_empty()
            && !effective.eq_ignore_ascii_case("auto")
            && !effective.eq_ignore_ascii_case("default")
            && !current_in_sess.eq_ignore_ascii_case(&combined_id)
        {
            if self.kind == ProviderKind::OpenCode {
                let first = self
                    .request(
                        "session/set_config_option",
                        json!({
                            "sessionId": session_id,
                            "configId": "model",
                            "value": effective
                        }),
                        Duration::from_secs(6),
                        false,
                    )
                    .await;
                if first.is_err() && base_family != effective {
                    let _ = self
                        .request(
                            "session/set_config_option",
                            json!({
                                "sessionId": session_id,
                                "configId": "model",
                                "value": base_family
                            }),
                            Duration::from_secs(6),
                            false,
                        )
                        .await;
                }
            } else {
                let direct = self
                    .request(
                        "session/set_model",
                        json!({
                            "sessionId": session_id,
                            "modelId": combined_id
                        }),
                        Duration::from_secs(8),
                        false,
                    )
                    .await;
                if let Err(err) = direct {
                    tracing::debug!(
                        provider = %self.kind.id(),
                        model = %combined_id,
                        "session/set_model combined variant fallback: {err:#}"
                    );
                    let base_try = if combined_id != base_family {
                        self.request(
                            "session/set_model",
                            json!({
                                "sessionId": session_id,
                                "modelId": base_family
                            }),
                            Duration::from_secs(6),
                            false,
                        )
                        .await
                    } else {
                        Err(err)
                    };
                    if base_try.is_err() {
                        let _ = self
                            .request(
                                "session/set_config_option",
                                json!({
                                    "sessionId": session_id,
                                    "configId": "model",
                                    "value": base_family
                                }),
                                Duration::from_secs(6),
                                false,
                            )
                            .await;
                    }
                } else {
                    tracing::info!(
                        provider = %self.kind.id(),
                        model = %combined_id,
                        "ACP model selected via session/set_model"
                    );
                }
            }
        }

        // Apply thought_level / effort if supported and not an orchestrator family.
        if !base_family.contains("orchestrator")
            && let Some(cfg_id) = self.effort_config_id.lock().await.clone()
        {
            let cur_effort_in_sess = sess_info
                .and_then(|s| s.get("configOptions").and_then(|v| v.as_array()))
                .and_then(|arr| {
                    arr.iter().find_map(|opt| {
                        let id = opt.get("id").and_then(|c| c.as_str()).unwrap_or("");
                        if id == cfg_id {
                            opt.get("currentValue").and_then(|c| c.as_str())
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or("");
            if !cur_effort_in_sess.eq_ignore_ascii_case(inferred_effort.as_str()) {
                let _ = self
                    .request(
                        "session/set_config_option",
                        json!({
                            "sessionId": session_id,
                            "configId": cfg_id,
                            "value": inferred_effort.as_str()
                        }),
                        Duration::from_secs(5),
                        false,
                    )
                    .await;
            }
        }

        *self.current_model.lock().await = Some(effective);
        *self.current_effort.lock().await = Some(inferred_effort);
    }

    async fn wait_for_inflight_drain(&self, max_wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + max_wait;
        while self.inflight_prompt_id.load(Ordering::SeqCst) != 0 {
            let Some(rem) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
                return false;
            };
            let notified = self.prompt_done_notify.notified();
            if self.inflight_prompt_id.load(Ordering::SeqCst) == 0 {
                return true;
            }
            if tokio::time::timeout(rem, notified).await.is_err() {
                return self.inflight_prompt_id.load(Ordering::SeqCst) == 0;
            }
        }
        true
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        let mut guard = self.stdin.lock().await;
        guard
            .write_all(format!("{payload}\n").as_bytes())
            .await
            .context("failed writing ACP notification")?;
        guard.flush().await?;
        Ok(())
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        track_as_prompt: bool,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        if track_as_prompt {
            self.inflight_prompt_id.store(id, Ordering::SeqCst);
        }

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        {
            let mut guard = self.stdin.lock().await;
            if let Err(e) = guard.write_all(format!("{payload}\n").as_bytes()).await {
                if track_as_prompt {
                    let _ = self.inflight_prompt_id.compare_exchange(
                        id,
                        0,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                    self.prompt_done_notify.notify_waiters();
                }
                self.pending.lock().await.remove(&id);
                return Err(e.into());
            }
            if let Err(e) = guard.flush().await {
                if track_as_prompt {
                    let _ = self.inflight_prompt_id.compare_exchange(
                        id,
                        0,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                    self.prompt_done_notify.notify_waiters();
                }
                self.pending.lock().await.remove(&id);
                return Err(e.into());
            }
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("ACP waiter dropped for `{method}`")),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                if track_as_prompt {
                    self.reset_session().await;
                }
                Err(anyhow!("ACP request `{method}` timed out after {timeout:?}"))
            }
        }
    }
}

fn extract_update_text(upd: &Value) -> String {
    if let Some(s) = upd.pointer("/content/text").and_then(|v| v.as_str()) {
        return s.to_string();
    }
    if let Some(arr) = upd.get("content").and_then(|v| v.as_array()) {
        let mut out = String::new();
        for item in arr {
            if let Some(s) = item.get("text").and_then(|v| v.as_str()) {
                out.push_str(s);
            }
        }
        return out;
    }
    if let Some(s) = upd.get("text").and_then(|v| v.as_str()) {
        return s.to_string();
    }
    String::new()
}

fn strip_effort_suffix(model: &str) -> &str {
    for suffix in ["-xhigh", "-high", "-medium", "-low", "-off"] {
        if let Some(base) = model.strip_suffix(suffix)
            && !base.is_empty()
        {
            return base;
        }
    }
    model
}

fn infer_effort_from_model(model: &str) -> Option<ModelEffort> {
    let low = model.to_ascii_lowercase();
    if low.ends_with("-off") {
        Some(ModelEffort::Off)
    } else if low.ends_with("-low") {
        Some(ModelEffort::Low)
    } else if low.ends_with("-medium") {
        Some(ModelEffort::Medium)
    } else if low.ends_with("-high") || low.ends_with("-xhigh") {
        Some(ModelEffort::High)
    } else {
        None
    }
}

fn push_unique_model(out: &mut Vec<ModelOption>, raw_id: &str, raw_name: &str) {
    let base_id = strip_effort_suffix(raw_id.trim());
    if base_id.is_empty() || out.iter().any(|m| m.id.eq_ignore_ascii_case(base_id)) {
        return;
    }
    let clean_name = raw_name
        .trim()
        .trim_end_matches(" (Low)")
        .trim_end_matches(" (Medium)")
        .trim_end_matches(" (High)")
        .trim_end_matches(" (XHigh)")
        .trim()
        .to_string();
    let display = if clean_name.is_empty() {
        base_id.to_string()
    } else {
        clean_name
    };
    out.push(ModelOption {
        id: base_id.to_string(),
        name: display,
        tag: String::new(),
    });
}

fn extract_available_models(sess: &Value) -> Vec<ModelOption> {
    let mut out: Vec<ModelOption> = Vec::new();

    if let Some(arr) = sess.pointer("/models/availableModels").and_then(|v| v.as_array()) {
        for item in arr {
            let id = item
                .get("modelId")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or(id);
            push_unique_model(&mut out, id, name);
        }
    }

    if out.is_empty()
        && let Some(opts) = sess.get("configOptions").and_then(|v| v.as_array())
    {
        for opt in opts {
            let cat = opt.get("category").and_then(|c| c.as_str()).unwrap_or("");
            let id = opt.get("id").and_then(|c| c.as_str()).unwrap_or("");
            if (cat == "model" || id == "model")
                && let Some(vals) = opt.get("options").and_then(|v| v.as_array())
            {
                for item in vals {
                    let mid = item
                        .get("value")
                        .or_else(|| item.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let name = item
                        .get("name")
                        .or_else(|| item.get("label"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(mid);
                    push_unique_model(&mut out, mid, name);
                }
            }
        }
    }

    out
}

fn is_session_busy_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("being cancelled")
        || msg.contains("being canceled")
        || msg.contains("wait for it to finish")
        || msg.contains("already running")
        || msg.contains("prompt in progress")
        || msg.contains("can't add this prompt")
}
