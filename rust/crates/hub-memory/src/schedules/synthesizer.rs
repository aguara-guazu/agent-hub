//! The synthesis over the engine assigned to facts.

use std::sync::Arc;

use super::ports::{Engine, SynthesisFailure, Synthesized, Synthesizer};
use crate::ai::{AiConfig, Extraction, Infer};
use crate::cancel::Cancel;
use crate::error::Error;
use crate::module::Reply;
use crate::store::Store;

const PROGRAMS: [&str; 3] = ["claude_code", "codex_cli", "kiro"];

pub struct EngineSynthesizer {
    pub store: Store,
    pub infer: Arc<dyn Infer>,
}

impl Synthesizer for EngineSynthesizer {
    fn engine(&self) -> Reply<'_, Option<Engine>, Error> {
        Box::pin(async {
            let config = self.store.read(AiConfig::load).await?;
            let away = config.extracts_remotely() && !config.remote_processing_enabled;
            if config.extraction == "disabled" || away {
                return Ok(None);
            }
            let model = config.extraction_model.clone();
            if PROGRAMS.contains(&config.extraction.as_str()) {
                let cli = Some(config.extraction.clone());
                return Ok((!model.is_empty()).then_some(Engine { cli, model }));
            }
            let model = match model.is_empty() {
                true => config.extraction.clone(),
                false => model,
            };
            Ok(Some(Engine { cli: None, model }))
        })
    }

    fn run<'a>(
        &'a self,
        asked: &'a Extraction,
        cancel: &'a Cancel,
    ) -> Reply<'a, Synthesized, SynthesisFailure> {
        Box::pin(async move {
            let config = self.store.read(AiConfig::load).await;
            let config = config.map_err(|_| SynthesisFailure::default())?;
            let answer = self.infer.extract(&config, asked, cancel).await;
            let answer = answer.map_err(|failure| {
                let code = failure.error.and_then(|error| error.code);
                SynthesisFailure {
                    quota_exhausted: code.as_deref() == Some("quota_exhausted"),
                }
            })?;
            let usage = answer.usage;
            Ok(Synthesized {
                value: (&answer.answer).into(),
                model: match usage.model.is_empty() {
                    true => config.extraction_model,
                    false => usage.model,
                },
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
            })
        })
    }
}
