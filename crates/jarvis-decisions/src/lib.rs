pub mod embed;
pub mod gemini;
pub mod jev;
pub mod router;

pub use embed::{
    EMBED_DIM, EMBED_MODEL_FALLBACK, EMBED_MODEL_PRIMARY, EmbeddingResult, GeminiEmbedder,
    cosine_dot, l2_normalize,
};
pub use gemini::{GeminiDecisionClient, ScreenCheckResult, Turn1Route, UtteranceRoute};
pub use jev::{JevBoxResult, JevClient};
pub use router::SystemOneEngine;
