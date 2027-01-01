use crate::embed::{EmbeddingResult, GeminiEmbedder};
use crate::gemini::{GeminiDecisionClient, ScreenCheckResult, UtteranceRoute};
use crate::jev::{JevBoxResult, JevClient};
use anyhow::Result;
use jarvis_core::{JarvisConfig, discover_gemini_credentials, discover_typesafe_key};
use std::time::Duration;

/// Unified System One engine routing free `gemini-decision-2`, `gemini-embedding-2` (768d),
/// and optional `TypeSafe Jev` (`Box`).
#[derive(Clone)]
pub struct SystemOneEngine {
    pub gemini: Option<GeminiDecisionClient>,
    pub embedder: Option<GeminiEmbedder>,
    pub jev: Option<JevClient>,
}

impl SystemOneEngine {
    pub fn from_config(cfg: &JarvisConfig) -> Self {
        let (gemini_keys, _) = discover_gemini_credentials(cfg);
        let first_key = gemini_keys.first().cloned();
        let gemini = gemini_keys
            .into_iter()
            .find_map(|k| GeminiDecisionClient::new(k).ok());
        let embedder = first_key.and_then(|k| GeminiEmbedder::new(k).ok());
        let jev = discover_typesafe_key(cfg).and_then(|k| JevClient::new(k).ok());
        Self {
            gemini,
            embedder,
            jev,
        }
    }

    pub fn status_badge(&self) -> &'static str {
        match (self.gemini.is_some(), self.jev.is_some()) {
            (true, true) => "D2+JEV",
            (true, false) => "DEC-2",
            (false, true) => "JEV",
            (false, false) => "LOCAL",
        }
    }

    pub async fn route_utterance(&self, text: &str) -> Result<Option<UtteranceRoute>> {
        let Some(client) = &self.gemini else {
            return Ok(None);
        };
        Ok(Some(client.route_utterance(text).await?))
    }

    pub async fn select_ui_candidate(
        &self,
        goal: &str,
        candidates: &[(String, String)],
    ) -> Result<Option<(String, f64)>> {
        let Some(client) = &self.gemini else {
            return Ok(None);
        };
        client.select_ui_candidate(goal, candidates).await
    }

    pub async fn verify_screen(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
    ) -> Result<Option<ScreenCheckResult>> {
        let Some(client) = &self.gemini else {
            return Ok(None);
        };
        Ok(Some(client.verify_screen_state(goal, jpeg_bytes).await?))
    }

    pub async fn ask_screen_yes_no(
        &self,
        question: &str,
        jpeg_bytes: &[u8],
    ) -> Result<Option<f64>> {
        let Some(client) = &self.gemini else {
            return Ok(None);
        };
        Ok(Some(client.ask_screen_yes_no(question, jpeg_bytes).await?))
    }

    pub async fn locate_box(
        &self,
        target: &str,
        jpeg_bytes: &[u8],
    ) -> Result<Option<JevBoxResult>> {
        let Some(client) = &self.jev else {
            return Ok(None);
        };
        client.locate_target_box(target, jpeg_bytes).await
    }

    pub async fn embed_document(&self, title: &str, text: &str) -> Result<Option<EmbeddingResult>> {
        let Some(emb) = &self.embedder else {
            return Ok(None);
        };
        Ok(Some(emb.embed_document(title, text).await?))
    }

    pub async fn embed_query(
        &self,
        query: &str,
        timeout: Duration,
    ) -> Result<Option<EmbeddingResult>> {
        let Some(emb) = &self.embedder else {
            return Ok(None);
        };
        Ok(Some(emb.embed_query(query, timeout).await?))
    }
}
