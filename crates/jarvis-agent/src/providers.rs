use crate::acp::AcpClient;
use crate::api_pool::{ApiQuotaPool, ApiTier};
use anyhow::{Context, Result, anyhow, bail};
use jarvis_core::{
    JarvisConfig, ModelEffort, ModelOption, ProviderInfo, ProviderKind, discover_env_or_cfg,
    discover_gemini_credentials,
};
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::mpsc;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434";
const OPENAI_CHAT_URL: &str = "https://api.openai.com/v1/chat/completions";
const OPENROUTER_CHAT_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const ANTHROPIC_MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const CLI_TURN_TIMEOUT: Duration = Duration::from_secs(75);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
/// Tight per-request cap for Direct Fast API pool calls so an overloaded model (e.g. 503/stall)
/// fails fast in 9s and rotates cleanly instead of hanging for 90s!
const DIRECT_FAST_TIMEOUT: Duration = Duration::from_secs(9);

/// Returns a crisp short Notch badge label for the active planning provider.
pub fn provider_tier_badge(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Antigravity => "ACP",
        ProviderKind::Codex => "CDX",
        ProviderKind::Claude => "CLD",
        ProviderKind::Cursor => "CUR",
        ProviderKind::OpenCode => "OPC",
        ProviderKind::Kiro => "KIR",
        ProviderKind::Grok => "GRK",
        ProviderKind::GeminiByok => "GEM",
        ProviderKind::OpenAiByok => "OAI",
        ProviderKind::AnthropicByok => "ANT",
        ProviderKind::OpenRouterByok => "OR",
        ProviderKind::OllamaLocal => "OLL",
    }
}

/// Returns the executable base names associated with a BYOS CLI provider.
pub fn cli_stems_for(kind: ProviderKind) -> &'static [&'static str] {
    match kind {
        ProviderKind::Antigravity => &["agy"],
        ProviderKind::Codex => &["codex"],
        ProviderKind::Claude => &["claude"],
        ProviderKind::Cursor => &["cursor-agent"],
        ProviderKind::OpenCode => &["opencode"],
        ProviderKind::Kiro => &["kiro", "kiro-cli"],
        ProviderKind::Grok => &["grok"],
        _ => &[],
    }
}

/// Resolves the CLI executable for a BYOS `ProviderKind` across `PATH` and standard Windows install locations.
pub fn resolve_provider_cli(kind: ProviderKind) -> Option<PathBuf> {
    let stems = cli_stems_for(kind);
    if stems.is_empty() {
        return None;
    }
    resolve_cli_executable(stems)
}

/// Resolves the first matching executable across Windows `PATH`, `%LOCALAPPDATA%\agy\bin`,
/// `%APPDATA%\npm`, `%USERPROFILE%\.local\bin`, `%LOCALAPPDATA%\Programs\*`, and common shims.
pub fn resolve_cli_executable(stems: &[&str]) -> Option<PathBuf> {
    let dirs = collect_cli_search_dirs();
    find_cli_in_dirs(&dirs, stems)
}

fn collect_cli_search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_unique = |path: PathBuf| {
        if path.as_os_str().is_empty() || !path.is_dir() {
            return;
        }
        let key = normalize_dir_key(&path);
        if seen.insert(key) {
            dirs.push(path);
        }
    };

    if let Some(raw_path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&raw_path) {
            push_unique(dir);
        }
    }

    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let local_path = PathBuf::from(local);
        push_unique(local_path.join("agy").join("bin"));
        push_unique(local_path.join("Microsoft").join("WinGet").join("Links"));
        push_unique(local_path.join("Microsoft").join("WindowsApps"));

        let programs = local_path.join("Programs");
        if let Ok(entries) = std::fs::read_dir(&programs) {
            let mut program_dirs: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            program_dirs.sort();
            for prog in program_dirs {
                push_unique(prog.clone());
                push_unique(prog.join("bin"));
                push_unique(prog.join("resources").join("app").join("bin"));
            }
        }
    }

    if let Ok(appdata) = std::env::var("APPDATA") {
        push_unique(PathBuf::from(appdata).join("npm"));
    }

    if let Ok(profile) = std::env::var("USERPROFILE") {
        let home = PathBuf::from(profile);
        push_unique(home.join(".local").join("bin"));
        push_unique(home.join(".opencode").join("bin"));
        push_unique(home.join(".cargo").join("bin"));
    }

    dirs
}

fn normalize_dir_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    #[cfg(windows)]
    {
        s.trim_end_matches(['\\', '/']).to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.trim_end_matches('/').to_string()
    }
}

pub(crate) fn find_cli_in_dirs(dirs: &[PathBuf], stems: &[&str]) -> Option<PathBuf> {
    #[cfg(windows)]
    let exts = [".exe", ".EXE", ".cmd", ".CMD", ".bat", ".BAT"];
    #[cfg(not(windows))]
    let exts = [""];

    for dir in dirs {
        for stem in stems {
            for ext in exts {
                let candidate = dir.join(format!("{stem}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub(crate) fn effective_ollama_url(cfg: &JarvisConfig) -> String {
    let trimmed = cfg.ollama_base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_OLLAMA_URL.to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn ollama_chat_completions_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let base = if trimmed.is_empty() {
        DEFAULT_OLLAMA_URL
    } else {
        trimmed
    };
    if base.ends_with("/v1/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

/// Discovers availability and human-readable status details for all 12 `ProviderKind` backends.
pub fn discover_all_providers(cfg: &JarvisConfig) -> Vec<ProviderInfo> {
    let search_dirs = collect_cli_search_dirs();
    let (gemini_keys, _) = discover_gemini_credentials(cfg);
    let openai_key = discover_env_or_cfg(&cfg.openai_api_key, &["OPENAI_API_KEY"]);
    let anthropic_key = discover_env_or_cfg(&cfg.anthropic_api_key, &["ANTHROPIC_API_KEY"]);
    let openrouter_key = discover_env_or_cfg(&cfg.openrouter_api_key, &["OPENROUTER_API_KEY"]);
    let ollama_url = effective_ollama_url(cfg);

    ProviderKind::ALL
        .into_iter()
        .map(|kind| {
            let (available, detail) = match kind {
                ProviderKind::Antigravity
                | ProviderKind::Codex
                | ProviderKind::Claude
                | ProviderKind::Cursor
                | ProviderKind::OpenCode
                | ProviderKind::Kiro
                | ProviderKind::Grok => {
                    if find_cli_in_dirs(&search_dirs, cli_stems_for(kind)).is_some() {
                        (true, "CLI detected".to_string())
                    } else {
                        (false, "Not installed".to_string())
                    }
                }
                ProviderKind::GeminiByok => {
                    if !gemini_keys.is_empty() {
                        if !cfg.gemini_api_key.trim().is_empty() {
                            (true, "API key saved".to_string())
                        } else {
                            (true, "API key ready (SesYaz/Env)".to_string())
                        }
                    } else {
                        (false, "Add API key".to_string())
                    }
                }
                ProviderKind::OpenAiByok => {
                    if openai_key.is_some() {
                        if !cfg.openai_api_key.trim().is_empty() {
                            (true, "API key saved".to_string())
                        } else {
                            (true, "API key ready (Env)".to_string())
                        }
                    } else {
                        (false, "Add API key".to_string())
                    }
                }
                ProviderKind::AnthropicByok => {
                    if anthropic_key.is_some() {
                        if !cfg.anthropic_api_key.trim().is_empty() {
                            (true, "API key saved".to_string())
                        } else {
                            (true, "API key ready (Env)".to_string())
                        }
                    } else {
                        (false, "Add API key".to_string())
                    }
                }
                ProviderKind::OpenRouterByok => {
                    if openrouter_key.is_some() {
                        if !cfg.openrouter_api_key.trim().is_empty() {
                            (true, "API key saved".to_string())
                        } else {
                            (true, "API key ready (Env)".to_string())
                        }
                    } else {
                        (false, "Add API key".to_string())
                    }
                }
                ProviderKind::OllamaLocal => (true, format!("Local {ollama_url}")),
            };

            ProviderInfo {
                kind,
                id: kind.id().to_string(),
                name: kind.display_name().to_string(),
                category: kind.category().to_string(),
                available,
                detail,
                default_model: kind.default_model().to_string(),
                models: kind.available_models(),
            }
        })
        .collect()
}

/// Formats the concise top-level `provider_status` badge shown in the Notch and Studio header.
pub fn format_provider_status(
    kind: ProviderKind,
    info: Option<&ProviderInfo>,
    acp_connected: bool,
) -> String {
    let name = kind.display_name();
    let available = info.map(|p| p.available).unwrap_or(false);

    if AcpClient::supports_acp(kind) {
        if acp_connected {
            format!("{name} · Ready")
        } else if available {
            format!("{name} · CLI Detected")
        } else {
            format!("{name} · Not Installed")
        }
    } else if kind.is_byos() {
        if available {
            format!("{name} · CLI Detected")
        } else {
            format!("{name} · Not Installed")
        }
    } else if kind == ProviderKind::OllamaLocal {
        format!("{name} · Ready")
    } else if available {
        format!("{name} · Ready")
    } else {
        format!("{name} · Add API Key")
    }
}

/// Multi-provider execution engine routing Tier 2 turns across all 12 BYOS, BYOK, and Local backends.
#[derive(Clone)]
pub struct MultiProviderEngine {
    acp: Arc<tokio::sync::Mutex<Option<AcpClient>>>,
    http: Client,
    api_pool: Arc<parking_lot::Mutex<ApiQuotaPool>>,
}

impl Default for MultiProviderEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiProviderEngine {
    pub fn new() -> Self {
        let http = Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            acp: Arc::new(tokio::sync::Mutex::new(None)),
            http,
            api_pool: Arc::new(parking_lot::Mutex::new(ApiQuotaPool::load_default())),
        }
    }

    /// Returns live remaining Direct Gemini API quota summary across all configured keys.
    pub fn api_quota_summary(&self, cfg: &JarvisConfig) -> String {
        let (keys, _) = discover_gemini_credentials(cfg);
        self.api_pool.lock().summary_for_keys(&keys)
    }

    /// Instant (<0.01 ms) RAM pre-flight check + slot reservation for Direct Gemini API.
    /// Returns `Some((text, actual_model_used))` on success, or `Ok(None)` in 0 ms when all
    /// keys/models for `tier` are exhausted/cooling (so caller falls straight to Antigravity ACP
    /// with ZERO wasted HTTP 429 retries!).
    pub async fn try_direct_gemini_tier(
        &self,
        cfg: &JarvisConfig,
        tier: ApiTier,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
    ) -> Result<Option<(String, String)>> {
        let (keys, _) = discover_gemini_credentials(cfg);
        if keys.is_empty() {
            return Ok(None);
        }

        let max_attempts = (keys.len() * 2).clamp(1, 6);
        let mut last_err: Option<anyhow::Error> = None;

        for _ in 0..max_attempts {
            let slot = self.api_pool.lock().reserve_slot(&keys, tier);
            let Some(slot) = slot else {
                // Every eligible key/model for this tier is exhausted or cooling — 0ms skip!
                return if let Some(e) = last_err {
                    Err(e)
                } else {
                    Ok(None)
                };
            };

            match self
                .call_gemini_rest(
                    &slot.api_key,
                    &slot.model,
                    system_prompt,
                    user_prompt,
                    jpeg_b64,
                    Some(DIRECT_FAST_TIMEOUT),
                )
                .await
            {
                Ok(text) => return Ok(Some((text, slot.model))),
                Err(GeminiCallError::Http { status, raw_body, detail }) => {
                    last_err = Some(anyhow!("Gemini API HTTP {status} ({}): {detail}", slot.model));
                    if matches!(status, 500 | 502 | 503 | 504) {
                        // Model overloaded on Google's side -> 2-min model cooldown (refunds RPD)
                        // and immediately rotate to the next healthy model!
                        self.api_pool.lock().record_model_overload(
                            &slot.key_fingerprint,
                            &slot.model,
                            120,
                        );
                        tracing::warn!(
                            status,
                            model = %slot.model,
                            "Direct Gemini model overloaded (5xx); cooling down 120s and rotating"
                        );
                        continue;
                    }
                    self.api_pool.lock().record_http_error(
                        &slot.key_fingerprint,
                        &slot.model,
                        status,
                        &raw_body,
                    );
                    if matches!(status, 401 | 403 | 429) {
                        tracing::warn!(
                            status,
                            model = %slot.model,
                            key_idx = slot.key_index,
                            "Quota pool rotating away from rate-limited/rejected key"
                        );
                        continue;
                    }
                    return Err(last_err.unwrap());
                }
                Err(GeminiCallError::Timeout(e)) => {
                    self.api_pool.lock().record_model_overload(
                        &slot.key_fingerprint,
                        &slot.model,
                        120,
                    );
                    tracing::warn!(
                        model = %slot.model,
                        "Direct Gemini model timed out after {}s; cooling down 120s and rotating",
                        DIRECT_FAST_TIMEOUT.as_secs()
                    );
                    last_err = Some(e);
                    continue;
                }
                Err(GeminiCallError::Transport(e)) => {
                    self.api_pool
                        .lock()
                        .refund_slot(&slot.key_fingerprint, &slot.model);
                    return Err(e);
                }
            }
        }

        if let Some(e) = last_err {
            Err(e)
        } else {
            Ok(None)
        }
    }

    /// Returns `true` if a warm ACP subprocess for `kind` is currently alive.
    pub async fn is_acp_connected(&self, kind: ProviderKind) -> bool {
        let guard = self.acp.lock().await;
        if let Some(ref client) = *guard
            && client.kind() == kind
        {
            return client.is_alive().await;
        }
        false
    }

    /// Connects (or reuses) a warm JSON-RPC 2.0 ACP client for `Antigravity`, `OpenCode`, or `Cursor`.
    pub async fn ensure_acp_connected(&self, kind: ProviderKind) -> Result<()> {
        if !AcpClient::supports_acp(kind) {
            bail!("{} does not use ACP transport", kind.display_name());
        }
        let mut guard = self.acp.lock().await;
        if let Some(ref client) = *guard {
            if client.kind() == kind && client.is_alive().await {
                return Ok(());
            }
            if let Some(old) = guard.take() {
                old.shutdown().await;
            }
        }
        let client = AcpClient::connect_for(kind).await?;
        *guard = Some(client);
        Ok(())
    }

    /// Connects and pre-warms an active ACP session (`session/new` + `session/set_model`)
    /// so Turn 1 has 0ms session setup.
    pub async fn prewarm_acp_session(
        &self,
        kind: ProviderKind,
        system_prompt: &str,
        model: &str,
        effort: ModelEffort,
    ) -> Result<()> {
        self.ensure_acp_connected(kind).await?;
        let guard = self.acp.lock().await;
        if let Some(ref client) = *guard {
            client.prewarm_session(system_prompt, model, effort).await?;
        }
        Ok(())
    }

    /// Immediately updates the active model and effort on the warm ACP session if connected.
    pub async fn sync_acp_model_and_effort(
        &self,
        kind: ProviderKind,
        model: &str,
        effort: ModelEffort,
    ) {
        let guard = self.acp.lock().await;
        if let Some(ref client) = *guard
            && client.kind() == kind
            && client.is_alive().await
        {
            client.update_model_and_effort(model, effort).await;
        }
    }

    /// Returns live models discovered from the connected ACP server for `kind` (if any).
    pub async fn discovered_acp_models(&self, kind: ProviderKind) -> Vec<ModelOption> {
        let guard = self.acp.lock().await;
        if let Some(ref client) = *guard
            && client.kind() == kind
        {
            return client.discovered_models().await;
        }
        Vec::new()
    }

    /// Performs a fast readiness check (and warms ACP when applicable) before starting a Tier 2 loop.
    pub async fn ensure_ready(&self, cfg: &JarvisConfig) -> Result<()> {
        match cfg.provider {
            ProviderKind::Antigravity | ProviderKind::OpenCode | ProviderKind::Cursor => {
                self.ensure_acp_connected(cfg.provider).await
            }
            ProviderKind::Codex
            | ProviderKind::Claude
            | ProviderKind::Kiro
            | ProviderKind::Grok => {
                let _ = require_cli_executable(cfg.provider)?;
                Ok(())
            }
            ProviderKind::GeminiByok => {
                let (keys, _) = discover_gemini_credentials(cfg);
                if keys.is_empty() {
                    bail!(
                        "Gemini API key not configured. Add it in Studio Settings or set GEMINI_API_KEY."
                    );
                }
                Ok(())
            }
            ProviderKind::OpenAiByok => {
                if discover_env_or_cfg(&cfg.openai_api_key, &["OPENAI_API_KEY"]).is_none() {
                    bail!(
                        "OpenAI API key not configured. Add it in Studio Settings or set OPENAI_API_KEY."
                    );
                }
                Ok(())
            }
            ProviderKind::AnthropicByok => {
                if discover_env_or_cfg(&cfg.anthropic_api_key, &["ANTHROPIC_API_KEY"]).is_none() {
                    bail!(
                        "Anthropic API key not configured. Add it in Studio Settings or set ANTHROPIC_API_KEY."
                    );
                }
                Ok(())
            }
            ProviderKind::OpenRouterByok => {
                if discover_env_or_cfg(&cfg.openrouter_api_key, &["OPENROUTER_API_KEY"]).is_none() {
                    bail!(
                        "OpenRouter API key not configured. Add it in Studio Settings or set OPENROUTER_API_KEY."
                    );
                }
                Ok(())
            }
            ProviderKind::OllamaLocal => Ok(()),
        }
    }

    /// Sends one multimodal/text reasoning turn to the currently configured `cfg.provider`.
    pub async fn prompt_turn(
        &self,
        cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
        new_session: bool,
    ) -> Result<String> {
        self.prompt_turn_streaming(cfg, system_prompt, user_prompt, jpeg_b64, new_session, None)
            .await
    }

    /// Runs an isolated one-shot side prompt (e.g. `Animate`) without polluting or resetting the
    /// primary warm ACP session.
    pub async fn prompt_isolated_side_turn(
        &self,
        cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<String> {
        match cfg.provider {
            ProviderKind::Antigravity | ProviderKind::OpenCode | ProviderKind::Cursor => {
                self.ensure_acp_connected(cfg.provider).await?;
                let guard = self.acp.lock().await;
                let client = guard.as_ref().ok_or_else(|| {
                    anyhow!("{} ACP client unavailable", cfg.provider.display_name())
                })?;
                let model = cfg.effective_model();
                client
                    .prompt_isolated_side_turn(system_prompt, user_prompt, &model, cfg.model_effort)
                    .await
            }
            _ => {
                self.prompt_turn(cfg, system_prompt, user_prompt, None, true)
                    .await
            }
        }
    }

    /// Sends one reasoning turn to `cfg.provider`, streaming raw text chunks to `chunk_tx`
    /// on ACP providers so complete steps can execute immediately without waiting for EOF.
    pub async fn prompt_turn_streaming(
        &self,
        cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
        new_session: bool,
        chunk_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<String> {
        match cfg.provider {
            ProviderKind::Antigravity | ProviderKind::OpenCode | ProviderKind::Cursor => {
                self.ensure_acp_connected(cfg.provider).await?;
                let guard = self.acp.lock().await;
                let client = guard.as_ref().ok_or_else(|| {
                    anyhow!("{} ACP client unavailable", cfg.provider.display_name())
                })?;
                let model = cfg.effective_model();
                client
                    .prompt_turn_streaming(
                        system_prompt,
                        user_prompt,
                        jpeg_b64,
                        new_session,
                        &model,
                        cfg.model_effort,
                        chunk_tx,
                    )
                    .await
            }
            ProviderKind::Codex => {
                self.prompt_codex_cli(cfg, system_prompt, user_prompt, jpeg_b64.is_some())
                    .await
            }
            ProviderKind::Claude => {
                self.prompt_claude_cli(cfg, system_prompt, user_prompt, jpeg_b64.is_some())
                    .await
            }
            ProviderKind::Kiro => {
                self.prompt_kiro_cli(cfg, system_prompt, user_prompt, jpeg_b64.is_some())
                    .await
            }
            ProviderKind::Grok => {
                self.prompt_grok_cli(cfg, system_prompt, user_prompt, jpeg_b64.is_some())
                    .await
            }
            ProviderKind::GeminiByok => {
                self.prompt_gemini_byok(cfg, system_prompt, user_prompt, jpeg_b64)
                    .await
            }
            ProviderKind::OpenAiByok => {
                let api_key = discover_env_or_cfg(&cfg.openai_api_key, &["OPENAI_API_KEY"])
                    .ok_or_else(|| {
                        anyhow!(
                            "OpenAI API key not configured. Add it in Studio Settings or set OPENAI_API_KEY."
                        )
                    })?;
                self.prompt_openai_compat(
                    ProviderKind::OpenAiByok,
                    OPENAI_CHAT_URL,
                    Some(&api_key),
                    &cfg.effective_model(),
                    system_prompt,
                    user_prompt,
                    jpeg_b64,
                    false,
                )
                .await
            }
            ProviderKind::OpenRouterByok => {
                let api_key =
                    discover_env_or_cfg(&cfg.openrouter_api_key, &["OPENROUTER_API_KEY"])
                        .ok_or_else(|| {
                            anyhow!(
                                "OpenRouter API key not configured. Add it in Studio Settings or set OPENROUTER_API_KEY."
                            )
                        })?;
                self.prompt_openai_compat(
                    ProviderKind::OpenRouterByok,
                    OPENROUTER_CHAT_URL,
                    Some(&api_key),
                    &cfg.effective_model(),
                    system_prompt,
                    user_prompt,
                    jpeg_b64,
                    true,
                )
                .await
            }
            ProviderKind::OllamaLocal => {
                let url = ollama_chat_completions_url(&cfg.ollama_base_url);
                self.prompt_openai_compat(
                    ProviderKind::OllamaLocal,
                    &url,
                    None,
                    &cfg.effective_model(),
                    system_prompt,
                    user_prompt,
                    jpeg_b64,
                    false,
                )
                .await
            }
            ProviderKind::AnthropicByok => {
                self.prompt_anthropic_byok(cfg, system_prompt, user_prompt, jpeg_b64)
                    .await
            }
        }
    }

    /// Cancels/resets the warm ACP session if one is active.
    pub async fn reset_session(&self) {
        let guard = self.acp.lock().await;
        if let Some(ref client) = *guard {
            client.reset_session().await;
        }
    }

    /// Shuts down any warm ACP subprocess cleanly.
    pub async fn shutdown(&self) {
        let mut guard = self.acp.lock().await;
        if let Some(client) = guard.take() {
            client.shutdown().await;
        }
    }

    async fn prompt_codex_cli(
        &self,
        cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
        has_image: bool,
    ) -> Result<String> {
        let exe = require_cli_executable(ProviderKind::Codex)?;
        let prompt = prepare_cli_prompt(&exe, system_prompt, user_prompt, has_image);
        let mut args = vec!["exec".to_string(), "--skip-git-repo-check".to_string()];
        let custom = cfg.custom_model.trim();
        if !custom.is_empty() && !custom.eq_ignore_ascii_case("auto") {
            args.push("--model".to_string());
            args.push(custom.to_string());
        }
        args.push(prompt);
        run_cli_oneshot(ProviderKind::Codex, &exe, &args, &[]).await
    }

    async fn prompt_claude_cli(
        &self,
        cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
        has_image: bool,
    ) -> Result<String> {
        let exe = require_cli_executable(ProviderKind::Claude)?;
        let prompt = prepare_cli_prompt(&exe, system_prompt, user_prompt, has_image);
        let mut args = vec![
            "-p".to_string(),
            prompt,
            "--output-format".to_string(),
            "text".to_string(),
        ];
        let custom = cfg.custom_model.trim();
        if !custom.is_empty() && !custom.eq_ignore_ascii_case("auto") {
            args.push("--model".to_string());
            args.push(custom.to_string());
        }
        run_cli_oneshot(ProviderKind::Claude, &exe, &args, &["CLAUDECODE"]).await
    }

    async fn prompt_kiro_cli(
        &self,
        _cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
        has_image: bool,
    ) -> Result<String> {
        let exe = require_cli_executable(ProviderKind::Kiro)?;
        let prompt = prepare_cli_prompt(&exe, system_prompt, user_prompt, has_image);
        let args = vec![
            "chat".to_string(),
            "--no-interactive".to_string(),
            prompt,
        ];
        run_cli_oneshot(ProviderKind::Kiro, &exe, &args, &[]).await
    }

    async fn prompt_grok_cli(
        &self,
        cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
        has_image: bool,
    ) -> Result<String> {
        let exe = require_cli_executable(ProviderKind::Grok)?;
        let prompt = prepare_cli_prompt(&exe, system_prompt, user_prompt, has_image);
        let mut args = vec!["-p".to_string(), prompt];
        let custom = cfg.custom_model.trim();
        if !custom.is_empty() && !custom.eq_ignore_ascii_case("auto") {
            args.push("--model".to_string());
            args.push(custom.to_string());
        }
        run_cli_oneshot(ProviderKind::Grok, &exe, &args, &[]).await
    }

    async fn prompt_gemini_byok(
        &self,
        cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
    ) -> Result<String> {
        let (keys, _) = discover_gemini_credentials(cfg);
        if keys.is_empty() {
            bail!(
                "Gemini API key not configured. Add it in Studio Settings or set GEMINI_API_KEY."
            );
        }

        let raw_model = cfg.effective_model();
        let model = raw_model.strip_prefix("models/").unwrap_or(&raw_model);
        let max_attempts = keys.len().clamp(1, 5);
        let mut last_err: Option<anyhow::Error> = None;

        for _ in 0..max_attempts {
            let slot = self.api_pool.lock().reserve_dynamic_model(&keys, model);
            let Some(slot) = slot else {
                bail!(
                    "All configured Gemini API keys have reached their quota/RPM limit for `{model}`."
                );
            };
            match self
                .call_gemini_rest(
                    &slot.api_key,
                    &slot.model,
                    system_prompt,
                    user_prompt,
                    jpeg_b64,
                    None,
                )
                .await
            {
                Ok(text) => return Ok(text),
                Err(GeminiCallError::Http { status, raw_body, detail }) => {
                    let err = anyhow!("Gemini API HTTP {status} ({}): {detail}", slot.model);
                    if matches!(status, 500 | 502 | 503 | 504) {
                        self.api_pool.lock().record_model_overload(
                            &slot.key_fingerprint,
                            &slot.model,
                            120,
                        );
                        return Err(err);
                    }
                    self.api_pool.lock().record_http_error(
                        &slot.key_fingerprint,
                        &slot.model,
                        status,
                        &raw_body,
                    );
                    if matches!(status, 401 | 403 | 429) {
                        tracing::warn!(status, model = %slot.model, "Gemini key rejected/rate-limited; rotating via quota pool");
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }
                Err(GeminiCallError::Timeout(e)) | Err(GeminiCallError::Transport(e)) => {
                    self.api_pool
                        .lock()
                        .refund_slot(&slot.key_fingerprint, &slot.model);
                    return Err(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow!("Gemini API request failed")))
    }

    async fn call_gemini_rest(
        &self,
        api_key: &str,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
        timeout_override: Option<Duration>,
    ) -> std::result::Result<String, GeminiCallError> {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
        );

        let mut parts = vec![json!({ "text": user_prompt })];
        if let Some(b64) = jpeg_b64
            && !b64.is_empty()
        {
            parts.push(json!({
                "inlineData": {
                    "mimeType": "image/jpeg",
                    "data": b64
                }
            }));
        }

        // CRITICAL: `gemini-4-hydrogen` and `gemini-helium` default to heavy unbounded thinking
        // (>15-90s!) when `thinkingConfig` is omitted! Pin `thinkingLevel: "LOW"` so they answer
        // in ~1-3s cleanly (note: `MINIMAL` is rejected with HTTP 400 on `gemini-4-hydrogen`).
        let mut gen_cfg = json!({
            "temperature": 0.2
        });
        if model.contains("hydrogen") || model.contains("helium") {
            gen_cfg["thinkingConfig"] = json!({ "thinkingLevel": "LOW" });
        }

        let mut body = json!({
            "contents": [
                {
                    "role": "user",
                    "parts": parts
                }
            ],
            "generationConfig": gen_cfg
        });
        if !system_prompt.trim().is_empty() {
            body["systemInstruction"] = json!({
                "parts": [{ "text": system_prompt }]
            });
        }

        let mut req = self
            .http
            .post(&url)
            .header("x-goog-api-key", api_key)
            .json(&body);
        if let Some(t) = timeout_override {
            req = req.timeout(t);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| {
                let is_to = e.is_timeout();
                let wrapped = anyhow!(e)
                    .context(format!("Gemini API request failed for model `{model}`"));
                if is_to {
                    GeminiCallError::Timeout(wrapped)
                } else {
                    GeminiCallError::Transport(wrapped)
                }
            })?;

        let status = resp.status();
        let raw_text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            let val: Value = serde_json::from_str(&raw_text)
                .context("Gemini API returned invalid JSON")
                .map_err(GeminiCallError::Transport)?;
            return extract_gemini_text(&val).map_err(GeminiCallError::Transport);
        }

        let detail = extract_api_error_detail(&raw_text);
        Err(GeminiCallError::Http {
            status: status.as_u16(),
            raw_body: raw_text,
            detail,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn prompt_openai_compat(
        &self,
        kind: ProviderKind,
        url: &str,
        api_key: Option<&str>,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
        openrouter_headers: bool,
    ) -> Result<String> {
        let mut messages = Vec::with_capacity(2);
        if !system_prompt.trim().is_empty() {
            messages.push(json!({
                "role": "system",
                "content": system_prompt
            }));
        }

        let user_content = if let Some(b64) = jpeg_b64
            && !b64.is_empty()
        {
            json!([
                { "type": "text", "text": user_prompt },
                {
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:image/jpeg;base64,{b64}")
                    }
                }
            ])
        } else {
            json!(user_prompt)
        };
        messages.push(json!({
            "role": "user",
            "content": user_content
        }));

        let body = json!({
            "model": model,
            "messages": messages
        });

        let mut req = self.http.post(url).json(&body);
        if let Some(key) = api_key {
            req = req.bearer_auth(key);
        }
        if openrouter_headers {
            req = req
                .header("HTTP-Referer", "https://yourjarvis.local")
                .header("X-Title", "YourJarvis");
        }

        let resp = req.send().await.with_context(|| {
            if kind == ProviderKind::OllamaLocal {
                format!("Ollama Local request to {url} failed — make sure Ollama is running")
            } else {
                format!("{} request failed", kind.display_name())
            }
        })?;

        let status = resp.status();
        let raw_text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let detail = extract_api_error_detail(&raw_text);
            bail!("{} HTTP {status}: {detail}", kind.display_name());
        }

        let val: Value = serde_json::from_str(&raw_text)
            .with_context(|| format!("{} returned invalid JSON", kind.display_name()))?;
        extract_openai_chat_text(&val, kind)
    }

    async fn prompt_anthropic_byok(
        &self,
        cfg: &JarvisConfig,
        system_prompt: &str,
        user_prompt: &str,
        jpeg_b64: Option<&str>,
    ) -> Result<String> {
        let api_key = discover_env_or_cfg(&cfg.anthropic_api_key, &["ANTHROPIC_API_KEY"])
            .ok_or_else(|| {
                anyhow!(
                    "Anthropic API key not configured. Add it in Studio Settings or set ANTHROPIC_API_KEY."
                )
            })?;

        let model = cfg.effective_model();
        let mut content = Vec::with_capacity(2);
        if let Some(b64) = jpeg_b64
            && !b64.is_empty()
        {
            content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": b64
                }
            }));
        }
        content.push(json!({
            "type": "text",
            "text": user_prompt
        }));

        let mut body = json!({
            "model": model,
            "max_tokens": 1024,
            "messages": [
                {
                    "role": "user",
                    "content": content
                }
            ]
        });
        if !system_prompt.trim().is_empty() {
            body["system"] = json!(system_prompt);
        }

        let resp = self
            .http
            .post(ANTHROPIC_MESSAGES_URL)
            .header("x-api-key", api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body)
            .send()
            .await
            .context("Anthropic API request failed")?;

        let status = resp.status();
        let raw_text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let detail = extract_api_error_detail(&raw_text);
            bail!("Anthropic API HTTP {status}: {detail}");
        }

        let val: Value =
            serde_json::from_str(&raw_text).context("Anthropic API returned invalid JSON")?;
        extract_anthropic_text(&val)
    }
}

enum GeminiCallError {
    Http {
        status: u16,
        raw_body: String,
        detail: String,
    },
    Timeout(anyhow::Error),
    Transport(anyhow::Error),
}

fn require_cli_executable(kind: ProviderKind) -> Result<PathBuf> {
    resolve_provider_cli(kind).ok_or_else(|| {
        let primary = cli_stems_for(kind).first().copied().unwrap_or(kind.id());
        anyhow!(
            "{} CLI (`{primary}`) is not installed or not in PATH.",
            kind.display_name()
        )
    })
}

fn is_batch_script(exe: &Path) -> bool {
    cfg!(windows)
        && exe
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "cmd" | "bat"))
            .unwrap_or(false)
}

fn prepare_cli_prompt(exe: &Path, system_prompt: &str, user_prompt: &str, has_image: bool) -> String {
    let mut combined = String::with_capacity(system_prompt.len() + user_prompt.len() + 128);
    if !system_prompt.trim().is_empty() {
        combined.push_str(system_prompt.trim());
        combined.push_str("\n\n");
    }
    combined.push_str(user_prompt.trim());
    if has_image {
        combined.push_str(
            "\n\n[Note: Screenshot omitted in CLI text mode — use UIA element IDs, hotkeys, open_url, or open_app.]",
        );
    }

    // Windows batch wrappers (`.cmd`/`.bat`) cannot receive `\r` or `\n` inside CLI args
    // and hit an 8,191-char command-line cap.
    if is_batch_script(exe) {
        let flattened = combined
            .replace("\r\n", " ")
            .replace(['\r', '\n', '\0'], " ");
        truncate_chars(&flattened, 6500)
    } else {
        combined
    }
}

async fn run_cli_oneshot(
    kind: ProviderKind,
    exe: &Path,
    args: &[String],
    strip_envs: &[&str],
) -> Result<String> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for env_key in strip_envs {
        cmd.env_remove(env_key);
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {} CLI (`{}`)", kind.display_name(), exe.display()))?;

    let output = tokio::time::timeout(CLI_TURN_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("{} CLI timed out after {:?}", kind.display_name(), CLI_TURN_TIMEOUT))?
        .with_context(|| format!("{} CLI execution failed", kind.display_name()))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        let err_detail = if !stderr.is_empty() {
            truncate_chars(&stderr, 320)
        } else if !stdout.is_empty() {
            truncate_chars(&stdout, 320)
        } else {
            format!("exit status {}", output.status)
        };
        bail!("{} CLI failed: {err_detail}", kind.display_name());
    }

    if !stdout.is_empty() {
        Ok(stdout)
    } else if !stderr.is_empty() {
        Ok(stderr)
    } else {
        bail!("{} CLI returned empty output", kind.display_name())
    }
}

pub(crate) fn extract_gemini_text(val: &Value) -> Result<String> {
    let parts = val
        .pointer("/candidates/0/content/parts")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            let reason = val
                .pointer("/candidates/0/finishReason")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    val.pointer("/promptFeedback/blockReason")
                        .and_then(|v| v.as_str())
                })
                .unwrap_or("empty candidates");
            anyhow!("Gemini API returned no content ({reason})")
        })?;

    // Prefer non-thought text parts (Gemini 2.5/3.5 thinking models tag internal thoughts with `"thought": true`).
    let mut answer = String::new();
    let mut fallback_all = String::new();
    for part in parts {
        let Some(text) = part.get("text").and_then(|v| v.as_str()) else {
            continue;
        };
        fallback_all.push_str(text);
        let is_thought = part
            .get("thought")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !is_thought {
            answer.push_str(text);
        }
    }

    let chosen = if !answer.trim().is_empty() {
        answer
    } else {
        fallback_all
    };
    if chosen.trim().is_empty() {
        bail!("Gemini API returned empty text response");
    }
    Ok(chosen)
}

pub(crate) fn extract_openai_chat_text(val: &Value, kind: ProviderKind) -> Result<String> {
    let content = val
        .pointer("/choices/0/message/content")
        .ok_or_else(|| anyhow!("{} response missing choices[0].message.content", kind.display_name()))?;

    if let Some(s) = content.as_str() {
        if s.trim().is_empty() {
            bail!("{} returned empty message content", kind.display_name());
        }
        return Ok(s.to_string());
    }

    if let Some(arr) = content.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(s) = item.get("text").and_then(|v| v.as_str()) {
                out.push_str(s);
            }
        }
        if !out.trim().is_empty() {
            return Ok(out);
        }
    }

    bail!("{} returned unreadable message content", kind.display_name())
}

pub(crate) fn extract_anthropic_text(val: &Value) -> Result<String> {
    let blocks = val
        .get("content")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("Anthropic API response missing `content` array"))?;

    let mut out = String::new();
    for block in blocks {
        if block.get("type").and_then(|v| v.as_str()) == Some("text")
            && let Some(text) = block.get("text").and_then(|v| v.as_str())
        {
            out.push_str(text);
        }
    }
    if out.trim().is_empty() {
        bail!("Anthropic API returned no text blocks");
    }
    Ok(out)
}

fn extract_api_error_detail(raw: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        if let Some(msg) = val.pointer("/error/message").and_then(|v| v.as_str()) {
            return truncate_chars(msg.trim(), 280);
        }
        if let Some(msg) = val.get("error").and_then(|v| v.as_str()) {
            return truncate_chars(msg.trim(), 280);
        }
        if let Some(msg) = val.get("message").and_then(|v| v.as_str()) {
            return truncate_chars(msg.trim(), 280);
        }
    }
    let clean = raw.trim();
    if clean.is_empty() {
        "no response body".to_string()
    } else {
        truncate_chars(clean, 280)
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}
