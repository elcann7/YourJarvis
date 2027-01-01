//! Official Google Gemini Embedding 2 (`gemini-embedding-2`, 768-dim Matryoshka) client
//! with automatic fallback to `gemini-embedding-001` and L2 unit normalization.
//!
//! Follows the official `gemini-embedding-2` retrieval prompt convention:
//! - Indexed document: `title: <title> | text: <text>`
//! - Retrieval query:  `task: search result | query: <query>`

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;

pub const EMBED_MODEL_PRIMARY: &str = "gemini-embedding-2";
pub const EMBED_MODEL_FALLBACK: &str = "gemini-embedding-001";
pub const EMBED_DIM: usize = 768;

#[derive(Debug, Clone)]
pub struct EmbeddingResult {
    pub model: String,
    pub values: Vec<f32>,
}

#[derive(Clone)]
pub struct GeminiEmbedder {
    api_key: String,
    http: Client,
}

impl GeminiEmbedder {
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        let key = api_key.into().trim().to_string();
        if key.is_empty() {
            bail!("Gemini API key is empty");
        }
        let http = Client::builder()
            .timeout(Duration::from_millis(3200))
            .build()
            .context("Failed to build GeminiEmbedder HTTP client")?;
        Ok(Self { api_key: key, http })
    }

    /// Formats a document string per official `gemini-embedding-2` retrieval convention.
    pub fn format_document(title: &str, text: &str) -> String {
        let t = title.trim();
        let b = text.trim();
        if t.is_empty() {
            format!("title: desktop memory | text: {b}")
        } else {
            format!("title: {t} | text: {b}")
        }
    }

    /// Formats a query string per official `gemini-embedding-2` retrieval convention.
    pub fn format_query(query: &str) -> String {
        format!("task: search result | query: {}", query.trim())
    }

    /// Embeds a memory document asynchronously (background indexing, 3s budget).
    pub async fn embed_document(&self, title: &str, text: &str) -> Result<EmbeddingResult> {
        let formatted = Self::format_document(title, text);
        self.embed_with_fallback(&formatted, "RETRIEVAL_DOCUMENT", Duration::from_millis(3000))
            .await
    }

    /// Embeds a live retrieval query with a strict latency budget (default 350 ms) so
    /// semantic recall never delays task execution if the network is slow or offline.
    pub async fn embed_query(
        &self,
        query: &str,
        timeout: Duration,
    ) -> Result<EmbeddingResult> {
        let formatted = Self::format_query(query);
        self.embed_with_fallback(&formatted, "RETRIEVAL_QUERY", timeout)
            .await
    }

    async fn embed_with_fallback(
        &self,
        text: &str,
        v1_task_type: &str,
        timeout: Duration,
    ) -> Result<EmbeddingResult> {
        match self
            .call_embed_endpoint(EMBED_MODEL_PRIMARY, text, None, timeout)
            .await
        {
            Ok(vec) => Ok(EmbeddingResult {
                model: EMBED_MODEL_PRIMARY.to_string(),
                values: vec,
            }),
            Err(primary_err) => {
                let vec = self
                    .call_embed_endpoint(EMBED_MODEL_FALLBACK, text, Some(v1_task_type), timeout)
                    .await
                    .with_context(|| {
                        format!("Primary {EMBED_MODEL_PRIMARY} failed ({primary_err:#}) and fallback {EMBED_MODEL_FALLBACK} failed")
                    })?;
                Ok(EmbeddingResult {
                    model: EMBED_MODEL_FALLBACK.to_string(),
                    values: vec,
                })
            }
        }
    }

    async fn call_embed_endpoint(
        &self,
        model: &str,
        text: &str,
        task_type: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<f32>> {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:embedContent?key={}",
            self.api_key
        );
        let body = build_embed_request_body(model, text, task_type, EMBED_DIM);
        let resp = self
            .http
            .post(&url)
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("HTTP send failed for {model}:embedContent"))?;

        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .with_context(|| format!("Invalid JSON from {model}:embedContent"))?;
        if !status.is_success() {
            bail!("{model}:embedContent HTTP {status}: {val}");
        }
        let mut vec = parse_embed_response(&val)?;
        l2_normalize(&mut vec);
        Ok(vec)
    }
}

pub(crate) fn build_embed_request_body(
    model: &str,
    text: &str,
    task_type: Option<&str>,
    dim: usize,
) -> Value {
    let mut obj = json!({
        "model": format!("models/{model}"),
        "content": {
            "parts": [{ "text": text }]
        },
        "outputDimensionality": dim
    });
    if let Some(tt) = task_type {
        obj["taskType"] = json!(tt);
    }
    obj
}

pub(crate) fn parse_embed_response(val: &Value) -> Result<Vec<f32>> {
    let arr = val
        .get("embedding")
        .and_then(|e| e.get("values"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("Missing `embedding.values` array in response"))?;
    if arr.is_empty() {
        bail!("Empty embedding vector returned");
    }
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let f = v
            .as_f64()
            .ok_or_else(|| anyhow!("Non-numeric embedding coordinate"))?;
        out.push(f as f32);
    }
    Ok(out)
}

/// L2-normalizes a vector in place so cosine similarity equals dot product.
pub fn l2_normalize(vec: &mut [f32]) {
    let norm_sq: f64 = vec.iter().map(|&x| (x as f64) * (x as f64)).sum();
    let norm = norm_sq.sqrt();
    if norm > 1e-9 {
        let inv = (1.0 / norm) as f32;
        for x in vec.iter_mut() {
            *x *= inv;
        }
    }
}

/// Cosine similarity for two L2-normalized vectors of matching length.
pub fn cosine_dot(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_gemini_embedding_2_query_and_document_conventions() {
        assert_eq!(
            GeminiEmbedder::format_document("whatsapp.exe", "Nazimə saat 6-7 yazıldı"),
            "title: whatsapp.exe | text: Nazimə saat 6-7 yazıldı"
        );
        assert_eq!(
            GeminiEmbedder::format_query("dostuma göndərdiyim görüş vaxtı"),
            "task: search result | query: dostuma göndərdiyim görüş vaxtı"
        );

        let v2_body = build_embed_request_body(
            EMBED_MODEL_PRIMARY,
            "task: search result | query: test",
            None,
            EMBED_DIM,
        );
        assert_eq!(v2_body["model"], "models/gemini-embedding-2");
        assert_eq!(v2_body["outputDimensionality"], 768);
        assert!(v2_body.get("taskType").is_none());

        let v1_body = build_embed_request_body(
            EMBED_MODEL_FALLBACK,
            "hello",
            Some("RETRIEVAL_QUERY"),
            EMBED_DIM,
        );
        assert_eq!(v1_body["taskType"], "RETRIEVAL_QUERY");
    }

    #[test]
    fn parses_response_normalizes_and_computes_cosine_dot() {
        let resp = json!({ "embedding": { "values": [3.0, 4.0, 0.0] } });
        let mut v = parse_embed_response(&resp).expect("should parse");
        l2_normalize(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-5);
        assert!((v[1] - 0.8).abs() < 1e-5);
        assert!((cosine_dot(&v, &v) - 1.0).abs() < 1e-5);
        assert!(cosine_dot(&v, &[0.0, 0.0, 1.0]).abs() < 1e-5);
    }
}
