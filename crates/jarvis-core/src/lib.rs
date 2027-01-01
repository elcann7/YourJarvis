pub mod brain;
pub mod config;
pub mod conversation_memory;
pub mod history;
pub mod ink_motion;
pub mod reflex;
pub mod spring;
pub mod state;

pub use brain::{BrainEpisode, BrainSummary, DesktopBrain, RetrievedMemory};
pub use config::{
    ActionMode, AmbientWatchMode, JarvisConfig, LiveEngine, ModelEffort, ModelOption, ProviderInfo,
    ProviderKind, VoiceBackend, VoiceLanguage, VoiceMode, discover_env_or_cfg,
    discover_gemini_credentials, discover_typesafe_key,
};
pub use conversation_memory::{ConversationEntry, ConversationMemory};
pub use history::{SavedSession, SessionArchive};
pub use ink_motion::{InkMotion, InkPart, eval_expr};
pub use reflex::{ReflexIntent, ReflexMatcher};
pub use spring::Spring1D;
pub use state::{
    IslandCommand, IslandPhase, IslandSnapshot, PendingConfirmation, RunRecord, ScreenAnnotation,
    SharedIslandState, TimelineStep,
};
