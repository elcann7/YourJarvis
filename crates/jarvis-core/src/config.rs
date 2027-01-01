use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// All supported planning/execution backends (BYOS subscriptions + BYOK APIs + Local).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[default]
    Antigravity,
    Codex,
    Claude,
    Cursor,
    OpenCode,
    Kiro,
    Grok,
    GeminiByok,
    OpenAiByok,
    AnthropicByok,
    OpenRouterByok,
    OllamaLocal,
}

impl ProviderKind {
    pub const ALL: [Self; 12] = [
        Self::Antigravity,
        Self::Codex,
        Self::Claude,
        Self::Cursor,
        Self::OpenCode,
        Self::Kiro,
        Self::Grok,
        Self::GeminiByok,
        Self::OpenAiByok,
        Self::AnthropicByok,
        Self::OpenRouterByok,
        Self::OllamaLocal,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Cursor => "cursor",
            Self::OpenCode => "opencode",
            Self::Kiro => "kiro",
            Self::Grok => "grok",
            Self::GeminiByok => "gemini-byok",
            Self::OpenAiByok => "openai-byok",
            Self::AnthropicByok => "anthropic-byok",
            Self::OpenRouterByok => "openrouter-byok",
            Self::OllamaLocal => "ollama-local",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::Codex => "ChatGPT / Codex",
            Self::Claude => "Claude Code",
            Self::Cursor => "Cursor",
            Self::OpenCode => "OpenCode",
            Self::Kiro => "Kiro",
            Self::Grok => "Grok",
            Self::GeminiByok => "Gemini API",
            Self::OpenAiByok => "OpenAI API",
            Self::AnthropicByok => "Anthropic API",
            Self::OpenRouterByok => "OpenRouter",
            Self::OllamaLocal => "Ollama Local",
        }
    }

    pub fn category(self) -> &'static str {
        match self {
            Self::Antigravity
            | Self::Codex
            | Self::Claude
            | Self::Cursor
            | Self::OpenCode
            | Self::Kiro
            | Self::Grok => "subscription",
            Self::OllamaLocal => "local",
            _ => "api",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Antigravity => "gemini-helium",
            Self::Codex => "gpt-6.3-astra",
            Self::Claude => "claude-sonnet-5-6",
            Self::Cursor => "auto",
            Self::OpenCode => "opencode/deepseek-v4.1-flash-free",
            Self::Kiro => "auto",
            Self::Grok => "grok-4.7",
            Self::GeminiByok => "gemini-3.5-flash-lite",
            Self::OpenAiByok => "gpt-5.4-mini",
            Self::AnthropicByok => "claude-sonnet-5-6",
            Self::OpenRouterByok => "google/gemini-2.5-flash",
            Self::OllamaLocal => "qwen2.5vl:7b",
        }
    }

    pub fn available_models(self) -> Vec<ModelOption> {
        let m = |id: &str, name: &str, tag: &str| ModelOption {
            id: id.to_string(),
            name: name.to_string(),
            tag: tag.to_string(),
        };
        match self {
            Self::Antigravity => vec![
                m("gemini-helium", "Gemini Helium", "Fast default"),
                m("gemini-4-hydrogen", "Gemini Hydrogen", "Lightweight"),
                m("gemini-4-neon", "Gemini Neon", "Balanced"),
                m("gemini-4-carbon", "Gemini Carbon", "Deep"),
                m("gemini-pro-orchestrator-neon", "Orchestrator (Neon)", "Multi-step"),
                m("gemini-pro-orchestrator", "Orchestrator (Carbon)", "Multi-step"),
                m("claude-sonnet-5-6", "Claude Sonnet 5.6", "Balanced"),
                m("claude-opus-5-6", "Claude Opus 5.6", "Flagship"),
                m("claude-sonnet-5-5", "Claude Sonnet 5.5", ""),
                m("claude-opus-5-5", "Claude Opus 5.5", ""),
            ],
            Self::Codex => vec![
                m("gpt-6.3-astra", "GPT-6.3 Astra", "Latest"),
                m("gpt-6.2-sol", "GPT-6.2 Sol", "Balanced"),
                m("gpt-6.1-terra", "GPT-6.1 Terra", ""),
                m("gpt-6-luna", "GPT-6 Luna", "Fast"),
            ],
            Self::Claude => vec![
                m("claude-sonnet-5-6", "Claude Sonnet 5.6", "Fast balanced"),
                m("claude-haiku-5-5", "Claude Haiku 5.5", "Ultra-fast"),
                m("claude-opus-5-6", "Claude Opus 5.6", "Flagship"),
                m("claude-fable-5-2", "Claude Fable 5.2", "Agents"),
            ],
            Self::Cursor => vec![
                m("auto", "Auto", "Default"),
                m("sonnet-4.5", "Sonnet 4.5", ""),
            ],
            Self::OpenCode => vec![
                m("opencode/deepseek-v4.1-flash-free", "DeepSeek V4.1 Flash Free", "Fast"),
                m("opencode-go/deepseek-v4.1-flash-fast", "DeepSeek V4.1 Flash Fast", "Fast"),
                m("opencode/big-pickle", "Big Pickle", ""),
            ],
            Self::Kiro => vec![
                m("auto", "Auto", "Default"),
                m("claude-haiku-4.5", "Claude Haiku 4.5", "Fast"),
            ],
            Self::Grok => vec![
                m("grok-4.7", "Grok 4.7", "Latest"),
                m("grok-4.6", "Grok 4.6", ""),
            ],
            Self::GeminiByok => vec![
                m("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite", "Fast 500/day"),
                m("gemini-helium", "Gemini Helium", "Smart 20/day"),
                m("gemini-4-hydrogen", "Gemini 4 Hydrogen", "Smart 20/day"),
                m("gemini-3.5-flash", "Gemini 3.5 Flash", "Next-gen"),
            ],
            Self::OpenAiByok => vec![
                m("gpt-5.4-mini", "GPT-5.4 Mini", "Fast default"),
                m("gpt-5.4", "GPT-5.4", "Flagship"),
                m("gpt-4.1-mini", "GPT-4.1 Mini", ""),
            ],
            Self::AnthropicByok => vec![
                m("claude-sonnet-5-6", "Claude Sonnet 5.6", "Fast balanced"),
                m("claude-haiku-5-5", "Claude Haiku 5.5", "Ultra-fast"),
                m("claude-opus-5-6", "Claude Opus 5.6", "Flagship"),
            ],
            Self::OpenRouterByok => vec![
                m("google/gemini-2.5-flash", "Gemini 2.5 Flash", "Fast"),
                m("anthropic/claude-sonnet-4.6", "Claude Sonnet 4.6", "Balanced"),
                m("openai/gpt-5.4-mini", "GPT-5.4 Mini", "Fast"),
            ],
            Self::OllamaLocal => vec![
                m("qwen2.5vl:7b", "Qwen2.5-VL 7B", "Vision default"),
                m("qwen2.5:7b", "Qwen2.5 7B", "Text fast"),
                m("llama3.2-vision:11b", "Llama 3.2 Vision 11B", "Vision"),
            ],
        }
    }

    pub fn is_byos(self) -> bool {
        self.category() == "subscription"
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub tag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub kind: ProviderKind,
    pub id: String,
    pub name: String,
    pub category: String,
    pub available: bool,
    pub detail: String,
    pub default_model: String,
    #[serde(default)]
    pub models: Vec<ModelOption>,
}

/// Controls how much autonomy YourJarvis has on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionMode {
    /// Autonomous clicks/typing with confirmation gates on destructive actions.
    #[default]
    Act,
    /// Highlights the target control and waits for explicit approval before clicking.
    Review,
    /// Visual-only guide: draws arrows/highlights/cards without moving your mouse.
    Guide,
}

impl ActionMode {
    pub fn next(self) -> Self {
        match self {
            Self::Act => Self::Review,
            Self::Review => Self::Guide,
            Self::Guide => Self::Act,
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Act => "ACT",
            Self::Review => "REV",
            Self::Guide => "GDE",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Act => "Act",
            Self::Review => "Review",
            Self::Guide => "Guide",
        }
    }
}

/// Selects the Live Mode model & protocol engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LiveEngine {
    /// `gemini-live-1` ultra-safe mini-helper mode (sub-second response, 20 RPD Free Tier, 70+
    /// languages, voice chat + open/tab/scroll/hotkey/animate + deep executor delegation; zero
    /// destructive shell/click tools). Recommended default.
    #[default]
    Live1Lite,
    /// `gemini-live-duplex-1` over Live Interactions API (`v1beta`), `thinking_level: "low"`,
    /// full-duplex overlapping AV & 1 FPS HD screen vision (Free Tier: 5 RPD, 65K TPM).
    Duplex1,
}

impl LiveEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live1Lite => "live-1-lite",
            Self::Duplex1 => "duplex-1",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Live1Lite => "Live 1 (Lite)",
            Self::Duplex1 => "Duplex 1 (Low)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceBackend {
    #[default]
    GeminiLive,
    LocalOffline,
}

/// How the voice toggle hotkey behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceMode {
    /// Hold hotkey to record, release to commit immediately with 0 ms silence wait.
    PushToTalk,
    /// Press once to record one utterance (auto-commits on silence), press again to stop.
    Toggle,
    /// Press once to stay live with local CPU VAD gating until pressed again.
    #[default]
    Continuous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceLanguage {
    #[default]
    AzEn,
    TrEn,
    En,
    RuEn,
    Auto,
    De,
    Es,
    Fr,
    Ar,
}

impl VoiceLanguage {
    pub const CYCLE: [Self; 9] = [
        Self::AzEn,
        Self::TrEn,
        Self::En,
        Self::RuEn,
        Self::Auto,
        Self::De,
        Self::Es,
        Self::Fr,
        Self::Ar,
    ];

    pub fn next(self) -> Self {
        let idx = Self::CYCLE.iter().position(|&l| l == self).unwrap_or(0);
        Self::CYCLE[(idx + 1) % Self::CYCLE.len()]
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::AzEn => "AZ",
            Self::TrEn => "TR",
            Self::En => "EN",
            Self::RuEn => "RU",
            Self::Auto => "AUTO",
            Self::De => "DE",
            Self::Es => "ES",
            Self::Fr => "FR",
            Self::Ar => "AR",
        }
    }

    pub fn reply_language_name(self) -> Option<&'static str> {
        match self {
            Self::AzEn => Some("Azerbaijani"),
            Self::TrEn => Some("Turkish"),
            Self::En => Some("English"),
            Self::RuEn => Some("Russian"),
            Self::Auto => None,
            Self::De => Some("German"),
            Self::Es => Some("Spanish"),
            Self::Fr => Some("French"),
            Self::Ar => Some("Arabic"),
        }
    }

    pub fn codes(self) -> &'static [&'static str] {
        // Official BCP-47 language codes for Gemini Live Transcribe (`gemini-transcribe-live-1`).
        // `AzEn` explicitly pins `["az-AZ", "tr-TR", "en-US"]` so short Azerbaijani utterances
        // never mis-detect into Persian/Arabic/Hebrew scripts while keeping English tech terms.
        match self {
            Self::AzEn => &["az-AZ", "tr-TR", "en-US"],
            Self::TrEn => &["tr-TR", "en-US"],
            Self::En => &["en-US"],
            Self::RuEn => &["ru-RU", "en-US"],
            Self::Auto => &[],
            Self::De => &["de-DE", "en-US"],
            Self::Es => &["es-ES", "en-US"],
            Self::Fr => &["fr-FR", "en-US"],
            Self::Ar => &["ar-EG", "en-US"],
        }
    }
}

/// How Ambient Screen Watch decides when newly typed text on screen is directed at YourJarvis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AmbientWatchMode {
    /// Zero false triggers: wakes when "Jarvis" appears, then stays Awake for 90s sliding window.
    #[default]
    WakeWord,
    /// Wake-word-free: uses free `DEC-2` (0 output tokens) to detect assistant commands on screen.
    AutoDec2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelEffort {
    Off,
    #[default]
    Low,
    Medium,
    High,
}

impl ModelEffort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_hotkey() -> String {
    "Alt+Shift+J".to_string()
}

fn default_ollama_url() -> String {
    "http://127.0.0.1:11434".to_string()
}

fn default_max_turns() -> u32 {
    12
}

fn default_max_reflex_calls() -> u32 {
    45
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JarvisConfig {
    #[serde(default)]
    pub provider: ProviderKind,
    #[serde(default)]
    pub custom_model: String,
    #[serde(default)]
    pub action_mode: ActionMode,
    #[serde(default)]
    pub voice_backend: VoiceBackend,
    /// Active Live Mode engine (`duplex-1` default via Live Interactions API, or `live-1-lite` fallback).
    #[serde(default)]
    pub live_engine: LiveEngine,
    #[serde(default)]
    pub voice_language: VoiceLanguage,
    #[serde(default)]
    pub model_effort: ModelEffort,
    /// Smart Hybrid Routing: routes quick 1-3 step everyday commands to direct Gemini Fast API
    /// (~0.5s first action) while keeping heavy/deep tasks (sign-up, Paint drawing, research,
    /// coding, Turn 2+) on Antigravity so daily API quota (500 RPD) is never wasted.
    #[serde(default)]
    pub hybrid_fast_api: bool,
    #[serde(default = "default_true")]
    pub privacy_shield: bool,
    #[serde(default = "default_true")]
    pub user_yield: bool,
    #[serde(default)]
    pub floating_notch: bool,
    #[serde(default)]
    pub gemini_api_key: String,
    /// Optional additional Gemini API keys for automatic quota-aware multi-key pooling
    /// (each key adds +500 Flash-Lite, +20 Helium, +20 Hydrogen RPD on Free Tier).
    #[serde(default)]
    pub gemini_api_keys: Vec<String>,
    #[serde(default)]
    pub typesafe_api_key: String,
    #[serde(default)]
    pub openai_api_key: String,
    #[serde(default)]
    pub anthropic_api_key: String,
    #[serde(default)]
    pub openrouter_api_key: String,
    #[serde(default = "default_ollama_url")]
    pub ollama_base_url: String,
    #[serde(default = "default_hotkey")]
    pub toggle_hotkey: String,
    /// Maximum reasoning turns per task (default 12; `0` = unlimited until done/stopped/yielded).
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    /// Keeps voice continuously listening (with local VAD gate) until toggled OFF so you can
    /// speak naturally and coach YourJarvis in real time.
    #[serde(default = "default_true")]
    pub continuous_voice: bool,
    /// Voice trigger mode: Push-to-Talk (hold & release), Toggle (single shot), or Continuous.
    #[serde(default)]
    pub voice_mode: VoiceMode,
    /// Allows safe reversible actions (focus/open app) to pre-execute during live speech `Interim`.
    #[serde(default = "default_true")]
    pub fast_voice_steering: bool,
    /// Shows the 120 Hz click-through animated matte-black AI cursor, ripple & Guide callout overlay.
    #[serde(default = "default_true")]
    pub virtual_cursor: bool,
    /// Optional external Read-Only Markdown / Obsidian Knowledge Vault folder path (never modified).
    #[serde(default)]
    pub knowledge_vault_path: String,
    /// Safety & budget cap per `run_decision_loop` live semantic reflex invocation (0 = disabled).
    #[serde(default = "default_max_reflex_calls")]
    pub max_reflex_calls: u32,
    /// Enables 0-token-at-idle Ambient Screen Watch (`Standby -> Awake 90s`, independent of UserYield).
    #[serde(default)]
    pub ambient_watch: bool,
    /// Ambient Screen Watch trigger mode (`wake-word` or `auto-dec2`).
    #[serde(default)]
    pub ambient_mode: AmbientWatchMode,
}

impl Default for JarvisConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Antigravity,
            custom_model: String::new(),
            action_mode: ActionMode::Act,
            voice_backend: VoiceBackend::GeminiLive,
            live_engine: LiveEngine::Duplex1,
            voice_language: VoiceLanguage::AzEn,
            model_effort: ModelEffort::Low,
            hybrid_fast_api: false,
            privacy_shield: true,
            user_yield: true,
            floating_notch: false,
            gemini_api_key: String::new(),
            gemini_api_keys: Vec::new(),
            typesafe_api_key: String::new(),
            openai_api_key: String::new(),
            anthropic_api_key: String::new(),
            openrouter_api_key: String::new(),
            ollama_base_url: default_ollama_url(),
            toggle_hotkey: default_hotkey(),
            max_turns: default_max_turns(),
            continuous_voice: true,
            voice_mode: VoiceMode::Continuous,
            fast_voice_steering: true,
            virtual_cursor: true,
            knowledge_vault_path: String::new(),
            max_reflex_calls: default_max_reflex_calls(),
            ambient_watch: false,
            ambient_mode: AmbientWatchMode::WakeWord,
        }
    }
}

impl JarvisConfig {
    pub fn effective_model(&self) -> String {
        let m = self.custom_model.trim();
        if m.is_empty() {
            self.provider.default_model().to_string()
        } else {
            m.to_string()
        }
    }

    pub fn data_dir() -> PathBuf {
        let base = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        base.join("YourJarvis")
    }

    pub fn config_path() -> PathBuf {
        Self::data_dir().join("config.json")
    }

    pub fn load_or_default() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(mut cfg) = serde_json::from_str::<Self>(&raw)
        {
            // Migrate legacy `Alt+Space` (conflicts with Windows system window menu) to `Alt+Shift+J`.
            let hk_norm = cfg.toggle_hotkey.trim().to_ascii_lowercase().replace(' ', "");
            if hk_norm.is_empty() || hk_norm == "alt+space" {
                cfg.toggle_hotkey = default_hotkey();
                let _ = cfg.save();
            }
            return cfg;
        }
        Self::default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)?;
        std::fs::write(path, body)?;
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
struct SesYazCompat {
    #[serde(default)]
    api_keys: Vec<String>,
    #[serde(default)]
    custom_vocabulary: Vec<String>,
}

/// Discovers Gemini API keys + custom vocabulary from JarvisConfig, env vars, or SesYaz config.
pub fn discover_gemini_credentials(cfg: &JarvisConfig) -> (Vec<String>, Vec<String>) {
    let mut keys = Vec::new();
    let mut vocab = Vec::new();

    if !cfg.gemini_api_key.trim().is_empty() {
        for part in cfg.gemini_api_key.split([',', '\n', '\r']) {
            let t = part.trim();
            if !t.is_empty() && !keys.iter().any(|k| k == t) {
                keys.push(t.to_string());
            }
        }
    }
    for raw_extra in &cfg.gemini_api_keys {
        for part in raw_extra.split([',', '\n', '\r']) {
            let t = part.trim();
            if !t.is_empty() && !keys.iter().any(|k| k == t) {
                keys.push(t.to_string());
            }
        }
    }
    // Only fall back to env vars / legacy SesYaz config when Novcept itself has NO keys configured,
    // so we NEVER silently mix in unrelated or duplicate-project keys behind the user's back!
    if keys.is_empty() {
        for env_key in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
            if let Ok(v) = std::env::var(env_key) {
                let t = v.trim();
                if !t.is_empty() && !keys.iter().any(|k| k == t) {
                    keys.push(t.to_string());
                }
            }
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let sesyaz_cfg = PathBuf::from(local).join("SesYaz").join("config.json");
        if let Ok(raw) = std::fs::read_to_string(sesyaz_cfg)
            && let Ok(parsed) = serde_json::from_str::<SesYazCompat>(&raw)
        {
            if keys.is_empty() {
                for k in parsed.api_keys {
                    let t = k.trim();
                    if !t.is_empty() && !keys.iter().any(|existing| existing == t) {
                        keys.push(t.to_string());
                    }
                }
            }
            vocab = parsed
                .custom_vocabulary
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(50)
                .collect();
        }
    }
    (keys, vocab)
}

pub fn discover_typesafe_key(cfg: &JarvisConfig) -> Option<String> {
    if !cfg.typesafe_api_key.trim().is_empty() {
        return Some(cfg.typesafe_api_key.trim().to_string());
    }
    for env_key in ["TYPESAFE_API_KEY", "JEV_API_KEY"] {
        if let Ok(v) = std::env::var(env_key) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

pub fn discover_env_or_cfg(saved: &str, envs: &[&str]) -> Option<String> {
    if !saved.trim().is_empty() {
        return Some(saved.trim().to_string());
    }
    for k in envs {
        if let Ok(v) = std::env::var(k) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}
