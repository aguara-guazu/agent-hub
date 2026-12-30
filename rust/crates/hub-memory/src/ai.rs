//! The engines the person chose, and what the memory asks of them.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_store::Transaction;

use crate::cancel::Cancel;
use crate::data::{js, object, string, truthy};
use crate::error::Result;
use crate::module::{JobFailure, Reply};
use crate::sql::one;

/// Vectors of different models never share an index: the id carries precision and revision.
pub const NATIVE_EMBEDDING_MODEL: &str = "embeddinggemma-2-native-q8-v1";

/// The `ai` row of the settings over the defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiConfig {
    pub extraction: String,
    pub extraction_model: String,
    pub extraction_reasoning_effort: String,
    pub embeddings_enabled: bool,
    pub embedding_model: String,
    pub ollama_url: String,
    pub remote_processing_enabled: bool,
    /// Identities and duplicates with high confidence are applied without waiting for a review.
    pub identity_auto_merge: bool,
    /// A source without project goes to the one the model names with high confidence.
    pub project_auto_assign: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            extraction: "disabled".into(),
            extraction_model: "deepseek-flash".into(),
            extraction_reasoning_effort: String::new(),
            embeddings_enabled: false,
            embedding_model: NATIVE_EMBEDDING_MODEL.into(),
            ollama_url: "http://127.0.0.1:11434".into(),
            remote_processing_enabled: false,
            identity_auto_merge: true,
            project_auto_assign: true,
        }
    }
}

impl AiConfig {
    pub fn load(sql: &Transaction<'_>) -> Result<Self> {
        let row = one(sql, "SELECT value FROM settings WHERE key='ai'", &[])?;
        let stored = row.as_ref().map_or(Ok(None), |row| row.json("value"))?;
        Ok(stored.map_or_else(Self::default, Self::over_defaults))
    }

    pub fn json(&self) -> JsValue {
        object([
            ("extraction", js(self.extraction.as_str())),
            ("extraction_model", js(self.extraction_model.as_str())),
            (
                "extraction_reasoning_effort",
                js(self.extraction_reasoning_effort.as_str()),
            ),
            ("embeddings_enabled", js(self.embeddings_enabled)),
            ("embedding_model", js(self.embedding_model.as_str())),
            ("ollama_url", js(self.ollama_url.as_str())),
            (
                "remote_processing_enabled",
                js(self.remote_processing_enabled),
            ),
            ("identity_auto_merge", js(self.identity_auto_merge)),
            ("project_auto_assign", js(self.project_auto_assign)),
        ])
    }

    fn over_defaults(stored: &JsValue) -> Self {
        let defaults = Self::default();
        let text = |key: &str, default: String| string(stored.get(key)).unwrap_or(default);
        let flag = |key: &str, default: bool| match stored.get(key) {
            None => default,
            value => truthy(value),
        };
        Self {
            extraction: text("extraction", defaults.extraction),
            extraction_model: text("extraction_model", defaults.extraction_model),
            extraction_reasoning_effort: text(
                "extraction_reasoning_effort",
                defaults.extraction_reasoning_effort,
            ),
            embeddings_enabled: flag("embeddings_enabled", defaults.embeddings_enabled),
            embedding_model: text("embedding_model", defaults.embedding_model),
            ollama_url: text("ollama_url", defaults.ollama_url),
            remote_processing_enabled: flag(
                "remote_processing_enabled",
                defaults.remote_processing_enabled,
            ),
            identity_auto_merge: flag("identity_auto_merge", defaults.identity_auto_merge),
            project_auto_assign: flag("project_auto_assign", defaults.project_auto_assign),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Embeddings {
    pub model: String,
    /// One for each text, in their order.
    pub vectors: Vec<Vec<f64>>,
}

/// A page of a PDF as a PNG image.
#[derive(Clone, Debug)]
pub struct PdfPage {
    pub image: Vec<u8>,
    pub page: u32,
    pub pages: u32,
}

/// The models that turn content into vectors, with the engine of `config`, and the readers of what
/// is not text.
pub trait Infer: Send + Sync {
    /// `query` when the texts are searched for rather than stored.
    fn embed<'a>(
        &'a self,
        config: &'a AiConfig,
        texts: Vec<String>,
        query: bool,
        cancel: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure>;

    /// `page` counts from one.
    fn pdf_page<'a>(&'a self, data: Vec<u8>, page: u32, cancel: &'a Cancel) -> Reply<'a, PdfPage>;
}

/// How long the vector of a search is kept, for whoever asks for its next page.
const KEPT_MS: i64 = 60_000;
const KEPT: usize = 50;

struct Kept {
    key: [String; 3],
    until: i64,
    vector: Arc<Embeddings>,
}

/// The vectors of what is searched for.
pub struct QueryVectors {
    infer: Arc<dyn Infer>,
    kept: Mutex<VecDeque<Kept>>,
}

impl QueryVectors {
    pub fn new(infer: Arc<dyn Infer>) -> Self {
        Self {
            infer,
            kept: Mutex::default(),
        }
    }

    pub async fn embed(
        &self,
        config: &AiConfig,
        text: &str,
        now: i64,
        cancel: &Cancel,
    ) -> Result<Arc<Embeddings>, JobFailure> {
        if !config.embeddings_enabled {
            let message = "Los embeddings locales todavía no están configurados";
            return Err(ContractError::new(409, message).into());
        }
        let key = [&config.ollama_url, &config.embedding_model, text].map(str::to_owned);
        let kept = || self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = kept()
            .iter()
            .find(|kept| kept.key == key && now < kept.until)
        {
            return Ok(found.vector.clone());
        }
        let texts = vec![text.to_owned()];
        let vector = Arc::new(self.infer.embed(config, texts, true, cancel).await?);
        let mut kept = kept();
        kept.retain(|kept| kept.key != key);
        if kept.len() >= KEPT {
            kept.pop_front();
        }
        kept.push_back(Kept {
            key,
            until: now + KEPT_MS,
            vector: vector.clone(),
        });
        Ok(vector)
    }
}
