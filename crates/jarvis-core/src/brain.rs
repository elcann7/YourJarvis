//! YourJarvis's Own Living Brain (`DesktopBrain`):
//!
//! Cleanly separated from the user's personal Obsidian/Markdown vault (which is strictly optional
//! and read-only), YourJarvis maintains its own structured memory under `%LOCALAPPDATA%\YourJarvis\brain\`:
//!
//! 1. **Profile (`profile.json`):** Long-term user facts & preferences (max 50).
//! 2. **Procedural Playbooks (`playbooks.json`):** Per-app learned "how-to" skills (max 5/app,
//!    auto-loaded whenever that foreground app is active so YourJarvis never forgets what you taught it).
//! 3. **Episodic Memory (`episodes.json`):** Distilled 1-line records of past tasks ("what we did
//!    together yesterday"), hard-capped at 400 items (FIFO hygiene) with optional 768-dim
//!    `gemini-embedding-2` unit vectors indexed asynchronously in the background.
//! 4. **Hybrid RAG (`retrieve_hybrid`):** Fuses sub-millisecond bilingual BM25 (AZ/TR/EN/RU
//!    diacritic-folded) with `gemini-embedding-2` cosine similarity via **Reciprocal Rank Fusion (RRF)**
//!    across episodes, playbooks, and any optional read-only external Markdown vault.
//!
//! Total memory injected into any single LLM turn is hard-capped at ~450 tokens (~1,800 chars).

use crate::config::JarvisConfig;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_PROFILE_FACTS: usize = 50;
pub const MAX_LESSONS_PER_APP: usize = 5;
pub const MAX_PLAYBOOK_APPS: usize = 48;
pub const MAX_EPISODES: usize = 400;
const MAX_VAULT_FILES: usize = 180;
const MAX_VAULT_CHUNKS: usize = 600;
const VAULT_CHUNK_CHARS: usize = 340;
const PROMPT_BUDGET_CHARS: usize = 1800;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainEpisode {
    pub id: String,
    pub timestamp: String,
    pub epoch_secs: u64,
    pub app: String,
    pub goal: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<Vec<f32>>,
}

#[derive(Debug, Clone)]
pub struct VaultChunk {
    pub source: String,
    pub heading: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RetrievedMemory {
    pub source: String,
    pub text: String,
    pub score: f32,
}

/// Lightweight UI summary pushed to YourJarvis Studio (without raw 768-dim float arrays).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrainSummary {
    pub facts: Vec<String>,
    pub playbooks: BTreeMap<String, Vec<String>>,
    pub directives: Vec<String>,
    pub episode_count: usize,
    pub embedded_count: usize,
    pub vault_path: String,
    pub vault_chunk_count: usize,
}

pub struct DesktopBrain {
    root_dir: PathBuf,
    pub facts: Vec<String>,
    pub playbooks: BTreeMap<String, Vec<String>>,
    pub episodes: Vec<BrainEpisode>,
    vault_path: String,
    vault_file_mtimes: HashMap<PathBuf, u64>,
    vault_chunks: Vec<VaultChunk>,
}

impl DesktopBrain {
    /// Loads YourJarvis's own brain from `%LOCALAPPDATA%\YourJarvis\brain\` and optionally scans
    /// the user's read-only external Markdown/Obsidian vault.
    pub fn load(vault_path: &str) -> Self {
        Self::load_from_dir(JarvisConfig::data_dir().join("brain"), vault_path)
    }

    pub fn load_from_dir(root_dir: PathBuf, vault_path: &str) -> Self {
        let facts: Vec<String> = read_json_or_default(&root_dir.join("profile.json"));
        let playbooks: BTreeMap<String, Vec<String>> =
            read_json_or_default(&root_dir.join("playbooks.json"));
        let mut episodes: Vec<BrainEpisode> =
            read_json_or_default(&root_dir.join("episodes.json"));
        if episodes.len() > MAX_EPISODES {
            let excess = episodes.len() - MAX_EPISODES;
            episodes.drain(..excess);
        }

        let mut brain = Self {
            root_dir,
            facts,
            playbooks,
            episodes,
            vault_path: String::new(),
            vault_file_mtimes: HashMap::new(),
            vault_chunks: Vec::new(),
        };
        brain.set_vault_path(vault_path);
        brain
    }

    pub fn episode_count(&self) -> usize {
        self.episodes.len()
    }

    pub fn embedded_count(&self) -> usize {
        self.episodes
            .iter()
            .filter(|e| e.vector.as_ref().is_some_and(|v| !v.is_empty()))
            .count()
    }

    pub fn vault_chunk_count(&self) -> usize {
        self.vault_chunks.len()
    }

    /// Returns true if there are enough archived episodes or external vault chunks to justify
    /// firing a semantic `gemini-embedding-2` query (zero wasted calls on empty/fresh sessions!).
    pub fn should_run_semantic_query(&self) -> bool {
        self.embedded_count() >= 4 || !self.vault_chunks.is_empty()
    }

    pub fn summary(&self, directives: &[String]) -> BrainSummary {
        BrainSummary {
            facts: self.facts.clone(),
            playbooks: self.playbooks.clone(),
            directives: directives.to_vec(),
            episode_count: self.episodes.len(),
            embedded_count: self.embedded_count(),
            vault_path: self.vault_path.clone(),
            vault_chunk_count: self.vault_chunks.len(),
        }
    }

    /// Adds a long-term user fact/preference (deduplicated case-insensitively) and persists it.
    pub fn add_fact(&mut self, fact: &str) -> bool {
        let clean = fact.trim();
        if clean.is_empty() {
            return false;
        }
        let folded = fold_text(clean);
        if self.facts.iter().any(|f| fold_text(f) == folded) {
            return false;
        }
        self.facts.push(truncate_chars(clean, 160));
        if self.facts.len() > MAX_PROFILE_FACTS {
            let excess = self.facts.len() - MAX_PROFILE_FACTS;
            self.facts.drain(..excess);
        }
        let _ = write_json(&self.root_dir.join("profile.json"), &self.facts);
        true
    }

    pub fn delete_fact(&mut self, fact: &str) -> bool {
        let target = fact.trim();
        let before = self.facts.len();
        self.facts.retain(|f| f != target);
        if self.facts.len() != before {
            let _ = write_json(&self.root_dir.join("profile.json"), &self.facts);
            return true;
        }
        false
    }

    /// Teaches YourJarvis a reusable procedural lesson scoped to an app (e.g. `whatsapp.exe`,
    /// `opera.exe`, or `general`) and persists `playbooks.json`.
    pub fn learn_playbook(&mut self, app: &str, lesson: &str) -> bool {
        let app_key = normalize_app_key(app);
        let clean = lesson.trim();
        if clean.is_empty() {
            return false;
        }
        let folded = fold_text(clean);
        let entry = self.playbooks.entry(app_key).or_default();
        if entry.iter().any(|l| fold_text(l) == folded) {
            return false;
        }
        entry.push(truncate_chars(clean, 180));
        if entry.len() > MAX_LESSONS_PER_APP {
            let excess = entry.len() - MAX_LESSONS_PER_APP;
            entry.drain(..excess);
        }
        while self.playbooks.len() > MAX_PLAYBOOK_APPS {
            if let Some(first_key) = self.playbooks.keys().next().cloned() {
                self.playbooks.remove(&first_key);
            } else {
                break;
            }
        }
        let _ = write_json(&self.root_dir.join("playbooks.json"), &self.playbooks);
        true
    }

    pub fn delete_playbook_lesson(&mut self, app: &str, lesson: &str) -> bool {
        let app_key = normalize_app_key(app);
        let (changed, remove_app) = {
            let Some(list) = self.playbooks.get_mut(&app_key) else {
                return false;
            };
            let before = list.len();
            list.retain(|l| l != lesson.trim());
            (list.len() != before, list.is_empty())
        };
        if remove_app {
            self.playbooks.remove(&app_key);
        }
        if changed || remove_app {
            let _ = write_json(&self.root_dir.join("playbooks.json"), &self.playbooks);
            return true;
        }
        false
    }

    /// Records a distilled 1-line episodic memory for a completed task and returns its new ID
    /// so the caller can asynchronously compute & attach its 768d `gemini-embedding-2` vector.
    ///
    /// Automatically filters out trivial 1-2 word voice noise / conversational filler when no
    /// real desktop action occurred so the RAG index stays clean and high-signal.
    pub fn record_episode(&mut self, app: &str, goal: &str, outcome: &str) -> Option<String> {
        self.record_episode_checked(app, goal, outcome, true)
    }

    pub fn record_episode_checked(
        &mut self,
        app: &str,
        goal: &str,
        outcome: &str,
        did_mutate_desktop: bool,
    ) -> Option<String> {
        let g = goal.trim();
        let o = outcome.trim();
        if !is_meaningful_episode(g, o, did_mutate_desktop) {
            return None;
        }
        let now_secs = unix_now_secs();
        let id = format!("ep-{now_secs}-{}", self.episodes.len());
        let ep = BrainEpisode {
            id: id.clone(),
            timestamp: format_utc_hm(now_secs),
            epoch_secs: now_secs,
            app: normalize_app_key(app),
            goal: truncate_chars(g, 140),
            outcome: truncate_chars(o, 150),
            embed_model: None,
            vector: None,
        };
        self.episodes.push(ep);
        if self.episodes.len() > MAX_EPISODES {
            let excess = self.episodes.len() - MAX_EPISODES;
            self.episodes.drain(..excess);
        }
        let _ = write_json(&self.root_dir.join("episodes.json"), &self.episodes);
        Some(id)
    }

    /// Attaches an asynchronously computed unit vector to an existing episode and persists it.
    pub fn attach_episode_embedding(
        &mut self,
        episode_id: &str,
        model: &str,
        vector: Vec<f32>,
    ) -> bool {
        if vector.is_empty() {
            return false;
        }
        if let Some(ep) = self.episodes.iter_mut().find(|e| e.id == episode_id) {
            ep.embed_model = Some(model.to_string());
            ep.vector = Some(vector);
            let _ = write_json(&self.root_dir.join("episodes.json"), &self.episodes);
            return true;
        }
        false
    }

    pub fn clear_episodes(&mut self) {
        self.episodes.clear();
        let _ = write_json(&self.root_dir.join("episodes.json"), &self.episodes);
    }

    /// Configures or refreshes the optional **read-only** external Markdown/Obsidian vault folder.
    /// Incremental by file mtime; never modifies any file inside the user's vault.
    pub fn set_vault_path(&mut self, raw_path: &str) {
        let clean = raw_path.trim().to_string();
        if clean != self.vault_path {
            self.vault_path = clean.clone();
            self.vault_file_mtimes.clear();
            self.vault_chunks.clear();
        }
        if self.vault_path.is_empty() {
            return;
        }
        self.refresh_vault_incremental();
    }

    pub fn refresh_vault_incremental(&mut self) {
        if self.vault_path.is_empty() {
            return;
        }
        let root = PathBuf::from(&self.vault_path);
        if !root.is_dir() {
            self.vault_chunks.clear();
            self.vault_file_mtimes.clear();
            return;
        }

        let mut md_files: Vec<(PathBuf, u64)> = Vec::new();
        collect_vault_markdown_files(&root, 0, 4, &mut md_files);
        if md_files.len() > MAX_VAULT_FILES {
            // Keep the most recently modified Markdown notes first.
            md_files.sort_by(|a, b| b.1.cmp(&a.1));
            md_files.truncate(MAX_VAULT_FILES);
        }

        let changed = md_files.len() != self.vault_file_mtimes.len()
            || md_files
                .iter()
                .any(|(p, mt)| self.vault_file_mtimes.get(p).copied() != Some(*mt));
        if !changed {
            return;
        }

        self.vault_file_mtimes.clear();
        self.vault_chunks.clear();
        for (path, mtime) in md_files {
            self.vault_file_mtimes.insert(path.clone(), mtime);
            if self.vault_chunks.len() >= MAX_VAULT_CHUNKS {
                break;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let rel = path
                .strip_prefix(&root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.to_string_lossy().to_string());
            chunk_markdown_note(&rel, &raw, &mut self.vault_chunks);
        }
    }

    /// Hybrid retrieval fusing **Local Bilingual BM25** (<0.5 ms) + optional **Gemini Embedding 2
    /// 768d cosine similarity** via **Reciprocal Rank Fusion (RRF)** across episodes, playbooks,
    /// and any optional read-only Markdown vault.
    pub fn retrieve_hybrid(
        &self,
        query: &str,
        query_vec: Option<(&str, &[f32])>,
        top_k: usize,
        skip_recent_episodes: usize,
    ) -> Vec<RetrievedMemory> {
        if top_k == 0 {
            return Vec::new();
        }
        let q_tokens = tokenize(query);
        if q_tokens.is_empty() && query_vec.is_none() {
            return Vec::new();
        }

        struct Candidate {
            source: String,
            text: String,
            tokens: Vec<String>,
            vec_score: Option<f32>,
            recency_bonus: f32,
        }

        let mut docs: Vec<Candidate> = Vec::new();
        let now = unix_now_secs();

        // Older episodes beyond what is already shown in Hot Working Memory (`RECENT SESSION`).
        let ep_end = self.episodes.len().saturating_sub(skip_recent_episodes);
        for ep in &self.episodes[..ep_end] {
            let text = format!("[{} · {}] {} -> {}", ep.timestamp, ep.app, ep.goal, ep.outcome);
            let vec_score = query_vec.and_then(|(q_model, q_v)| {
                if ep.embed_model.as_deref() == Some(q_model)
                    && let Some(ref ev) = ep.vector
                    && ev.len() == q_v.len()
                {
                    let s = dot_product(ev, q_v);
                    (s > 0.42).then_some(s)
                } else {
                    None
                }
            });
            let age_hours = now.saturating_sub(ep.epoch_secs) as f32 / 3600.0;
            let recency_bonus = 1.0 / (1.0 + age_hours / 24.0);
            docs.push(Candidate {
                source: format!("episode:{}", ep.app),
                tokens: tokenize(&text),
                text,
                vec_score,
                recency_bonus,
            });
        }

        // Cross-app playbooks (in case user mentions another app or general skill).
        for (app, lessons) in &self.playbooks {
            for lesson in lessons {
                let text = format!("[Playbook · {app}] {lesson}");
                docs.push(Candidate {
                    source: format!("playbook:{app}"),
                    tokens: tokenize(&text),
                    text,
                    vec_score: None,
                    recency_bonus: 0.35,
                });
            }
        }

        // Optional read-only external Markdown vault chunks.
        for vc in &self.vault_chunks {
            let label = if vc.heading.is_empty() {
                vc.source.clone()
            } else {
                format!("{} > {}", vc.source, vc.heading)
            };
            let text = format!("[Vault: {label}] {}", vc.text);
            docs.push(Candidate {
                source: format!("vault:{}", vc.source),
                tokens: tokenize(&text),
                text,
                vec_score: None,
                recency_bonus: 0.1,
            });
        }

        if docs.is_empty() {
            return Vec::new();
        }

        // 1. Lexical BM25 scores
        let n_docs = docs.len() as f32;
        let avg_dl = (docs.iter().map(|d| d.tokens.len()).sum::<usize>() as f32 / n_docs).max(1.0);
        let mut df: HashMap<&str, usize> = HashMap::new();
        let q_set: HashSet<&str> = q_tokens.iter().map(|s| s.as_str()).collect();
        for doc in &docs {
            let seen: HashSet<&str> = doc.tokens.iter().map(|s| s.as_str()).collect();
            for &qt in &q_set {
                if seen.contains(qt) {
                    *df.entry(qt).or_insert(0) += 1;
                }
            }
        }

        let mut lex_ranked: Vec<(usize, f32)> = Vec::new();
        for (idx, doc) in docs.iter().enumerate() {
            let dl = doc.tokens.len() as f32;
            let mut bm25 = 0.0f32;
            for &qt in &q_set {
                let tf = doc.tokens.iter().filter(|t| t.as_str() == qt).count() as f32;
                if tf <= 0.0 {
                    continue;
                }
                let doc_freq = *df.get(qt).unwrap_or(&0) as f32;
                let idf = ((n_docs - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln().max(0.1);
                let k1 = 1.5;
                let b = 0.75;
                bm25 += idf * (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / avg_dl));
            }
            if bm25 > 0.25 {
                lex_ranked.push((idx, bm25));
            }
        }
        lex_ranked.sort_by(|a, b| b.1.total_cmp(&a.1));

        // 2. Semantic vector cosine ranks (when `gemini-embedding-2` query vector arrived)
        let mut sem_ranked: Vec<(usize, f32)> = docs
            .iter()
            .enumerate()
            .filter_map(|(idx, d)| d.vec_score.map(|s| (idx, s)))
            .collect();
        sem_ranked.sort_by(|a, b| b.1.total_cmp(&a.1));

        // 3. Reciprocal Rank Fusion (RRF, k = 60) + gentle recency tie-breaker
        let mut rrf_scores: HashMap<usize, f32> = HashMap::new();
        for (rank, &(idx, _)) in lex_ranked.iter().take(24).enumerate() {
            *rrf_scores.entry(idx).or_insert(0.0) += 1.0 / (60.0 + rank as f32 + 1.0);
        }
        for (rank, &(idx, sim)) in sem_ranked.iter().take(24).enumerate() {
            let weight = if sim >= 0.65 { 1.35 } else { 1.1 };
            *rrf_scores.entry(idx).or_insert(0.0) += weight / (60.0 + rank as f32 + 1.0);
        }

        let mut fused: Vec<(usize, f32)> = rrf_scores
            .into_iter()
            .map(|(idx, s)| (idx, s + docs[idx].recency_bonus * 0.002))
            .collect();
        fused.sort_by(|a, b| b.1.total_cmp(&a.1));

        fused
            .into_iter()
            .take(top_k)
            .map(|(idx, score)| RetrievedMemory {
                source: docs[idx].source.clone(),
                text: docs[idx].text.clone(),
                score,
            })
            .collect()
    }

    /// Formats a strictly bounded (~450 token max) prompt section combining:
    /// - User profile facts
    /// - Active foreground app procedural playbooks (`general` + active `process_name`)
    /// - Top-K hybrid RAG recalled memories
    pub fn format_prompt_block(
        &self,
        active_app: &str,
        recalled: &[RetrievedMemory],
    ) -> String {
        let mut out = String::with_capacity(900);

        if !self.facts.is_empty() {
            out.push_str("USER PROFILE & FACTS:\n");
            for f in self.facts.iter().take(12) {
                if out.len() > PROMPT_BUDGET_CHARS / 2 {
                    break;
                }
                out.push_str(&format!("- {}\n", truncate_chars(f, 120)));
            }
        }

        let app_key = normalize_app_key(active_app);
        let mut active_lessons: Vec<&String> = Vec::new();
        if !app_key.is_empty()
            && app_key != "general"
            && let Some(list) = self.playbooks.get(&app_key)
        {
            active_lessons.extend(list.iter().take(MAX_LESSONS_PER_APP));
        }
        if let Some(general_lessons) = self.playbooks.get("general") {
            active_lessons.extend(general_lessons.iter().take(3));
        }
        if !active_lessons.is_empty() {
            out.push_str(&format!("APP PLAYBOOK ({app_key}):\n"));
            for l in active_lessons {
                if out.len() > (PROMPT_BUDGET_CHARS * 3) / 4 {
                    break;
                }
                out.push_str(&format!("- {}\n", truncate_chars(l, 150)));
            }
        }

        if !recalled.is_empty() {
            out.push_str("RECALLED MEMORIES (Hybrid RAG):\n");
            for m in recalled.iter().take(3) {
                if out.len() > PROMPT_BUDGET_CHARS {
                    break;
                }
                out.push_str(&format!("- {}\n", truncate_chars(&m.text, 220)));
            }
        }

        out
    }
}

pub fn normalize_app_key(raw: &str) -> String {
    let t = raw.trim().to_ascii_lowercase();
    if t.is_empty() {
        "general".to_string()
    } else {
        t
    }
}

/// Filters trivial voice noise / 1-2 word filler ("varsan", "pal", "salam", "deməli belə eləyək")
/// from polluting the semantic RAG index when no actual desktop mutation took place.
pub fn is_meaningful_episode(goal: &str, outcome: &str, did_mutate_desktop: bool) -> bool {
    let g = goal.trim();
    if g.is_empty() {
        return false;
    }
    if did_mutate_desktop {
        return g.chars().count() >= 4;
    }
    let folded = fold_text(g);
    let words: Vec<&str> = folded.split_whitespace().collect();
    if words.is_empty() {
        return false;
    }
    let filler_only = [
        "salam", "hello", "hi", "varsan", "burdasan", "pal", "ok", "okay", "yaxsi", "beli", "he",
        "xeyr", "yox", "demeli", "bele", "eleyek", "test", "hmmm", "aha", "nece", "ay", "sag",
        "ol", "cox", "tesekkur", "thanks", "merci", "davay", "bashla", "basla",
    ];
    if words.len() <= 3 && words.iter().all(|w| filler_only.contains(w)) {
        return false;
    }
    if words.len() == 1 && g.chars().count() < 10 {
        return false;
    }
    g.chars().count() >= 12 || outcome.trim().chars().count() >= 40
}

/// Bilingual diacritic-folding normalizer (Azerbaijani, Turkish, Russian, English) for local BM25.
pub fn fold_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            'ə' | 'Ə' => out.push('e'),
            'ı' | 'İ' | 'I' => out.push('i'),
            'ş' | 'Ş' => out.push('s'),
            'ğ' | 'Ğ' => out.push('g'),
            'ç' | 'Ç' => out.push('c'),
            'ö' | 'Ö' => out.push('o'),
            'ü' | 'Ü' => out.push('u'),
            c if c.is_alphanumeric() => {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
            _ => out.push(' '),
        }
    }
    out
}

fn tokenize(raw: &str) -> Vec<String> {
    fold_text(raw)
        .split_whitespace()
        .filter(|w| w.chars().count() >= 2)
        .map(String::from)
        .collect()
}

fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn read_json_or_default<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<T>(&s).ok())
        .unwrap_or_default()
}

fn write_json<T: Serialize>(path: &Path, val: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(val)?;
    std::fs::write(path, body)?;
    Ok(())
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn format_utc_hm(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn collect_vault_markdown_files(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<(PathBuf, u64)>,
) {
    if depth > max_depth {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if path.is_dir() {
            if name.starts_with('.')
                || matches!(
                    name.as_str(),
                    "node_modules"
                        | "target"
                        | "scratch"
                        | "output"
                        | "receipts"
                        | "media"
                        | "scripts"
                        | "__pycache__"
                )
            {
                continue;
            }
            collect_vault_markdown_files(&path, depth + 1, max_depth, out);
        } else if name.ends_with(".md")
            && !name.starts_with(".~")
            && let Ok(meta) = entry.metadata()
            && meta.len() > 16
            && meta.len() < 128_000
        {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push((path, mtime));
        }
    }
}

fn chunk_markdown_note(source: &str, raw: &str, out: &mut Vec<VaultChunk>) {
    let mut heading = String::new();
    let mut buf = String::new();

    let flush = |heading: &str, buf: &mut String, out: &mut Vec<VaultChunk>| {
        let trimmed = buf.trim();
        if trimmed.len() >= 24 && out.len() < MAX_VAULT_CHUNKS {
            out.push(VaultChunk {
                source: source.to_string(),
                heading: heading.to_string(),
                text: truncate_chars(trimmed, VAULT_CHUNK_CHARS),
            });
        }
        buf.clear();
    };

    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            flush(&heading, &mut buf, out);
            heading = t.trim_start_matches('#').trim().to_string();
        } else if t.is_empty() {
            if buf.len() >= 180 {
                flush(&heading, &mut buf, out);
            }
        } else if !t.starts_with("<!--") && !t.starts_with("```") {
            if !buf.is_empty() {
                buf.push(' ');
            }
            buf.push_str(t);
            if buf.len() >= VAULT_CHUNK_CHARS {
                flush(&heading, &mut buf, out);
            }
        }
    }
    flush(&heading, &mut buf, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_brain_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "yourjarvis-brain-test-{tag}-{}",
            unix_now_secs()
        ));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn bilingual_bm25_and_semantic_rrf_recall_work_together() {
        let dir = temp_brain_dir("rrf");
        let mut brain = DesktopBrain::load_from_dir(dir.clone(), "");
        brain.add_fact("User name: Elcan");
        brain.learn_playbook("whatsapp.exe", "Edit message via right_click -> Düzenle");
        let id1 = brain
            .record_episode(
                "whatsapp.exe",
                "Nazimə mesaj göndər ki, saat 6-7-də görüşəcək",
                "Mesaj Nazimə göndərildi",
            )
            .unwrap();
        let id2 = brain
            .record_episode(
                "mspaint.exe",
                "NBA loqosu çək",
                "Loqo çəkildi",
            )
            .unwrap();

        // Attach orthogonal synthetic 4-dim unit vectors (simulating 768d Gemini Embedding 2).
        brain.attach_episode_embedding(&id1, "gemini-embedding-2", vec![0.98, 0.19, 0.0, 0.0]);
        brain.attach_episode_embedding(&id2, "gemini-embedding-2", vec![0.0, 0.0, 0.98, 0.19]);

        // 1. Lexical diacriticless recall (0 network)
        let lex = brain.retrieve_hybrid("Nazime gonderdiyim saat", None, 2, 0);
        assert!(!lex.is_empty());
        assert!(lex[0].text.contains("Nazimə"));

        // 2. Pure semantic recall (ZERO overlapping keywords, retrieved solely via embedding vector!)
        let q_vec = [0.99f32, 0.14, 0.0, 0.0];
        let sem = brain.retrieve_hybrid(
            "dostumla plan",
            Some(("gemini-embedding-2", &q_vec)),
            2,
            0,
        );
        assert!(!sem.is_empty());
        assert!(sem[0].text.contains("Nazimə"));

        // 3. App playbook scoping & prompt formatting
        let block = brain.format_prompt_block("whatsapp.exe", &sem);
        assert!(block.contains("User name: Elcan"));
        assert!(block.contains("right_click -> Düzenle"));
        assert!(block.contains("RECALLED MEMORIES"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_markdown_vault_scanner_indexes_notes_and_skips_hidden_dirs() {
        let dir = temp_brain_dir("vault");
        let vault = dir.join("my-vault");
        std::fs::create_dir_all(vault.join(".git")).unwrap();
        std::fs::create_dir_all(vault.join("notes")).unwrap();
        std::fs::write(
            vault.join(".git").join("secret.md"),
            "# Secret\nShould never be indexed from hidden .git directory.",
        )
        .unwrap();
        std::fs::write(
            vault.join("notes").join("project.md"),
            "# YourJarvis\nElcan AzTU Kompüter Elmləri tələbəsidir və RTX 5060 PC işlədir.",
        )
        .unwrap();

        let brain = DesktopBrain::load_from_dir(dir.join("brain"), &vault.to_string_lossy());
        assert_eq!(brain.vault_chunk_count(), 1);
        let hits = brain.retrieve_hybrid("RTX 5060 AzTU", None, 2, 0);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].source.starts_with("vault:"));
        assert!(hits[0].text.contains("RTX 5060"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn episode_filter_skips_trivial_filler_and_keeps_real_tasks() {
        assert!(!is_meaningful_episode("varsan", "Bəli, buradayam!", false));
        assert!(!is_meaningful_episode("pal", "Anlamadım", false));
        assert!(!is_meaningful_episode("Deməli, belə eləyək.", "Buyur.", false));
        assert!(is_meaningful_episode("WhatsApp aç", "WhatsApp açıldı", true));
        assert!(is_meaningful_episode(
            "Nazimə saat 6-7 görüş mesajı göndər",
            "Mesaj göndərildi",
            true
        ));
    }
}
