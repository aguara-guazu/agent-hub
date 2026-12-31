//! All the engines together: the ones of the person here, and the models of this computer in what
//! `native` has.

use std::sync::Arc;

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::ai::{
    AiConfig, Embeddings, Extracted, Extraction, Infer, NATIVE_EMBEDDING_MODEL, PdfPage,
};
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::{JobFailure, Reply};

use crate::opencode::OpenCode;
use crate::programs::Programs;
use crate::services::Services;

pub struct Person<N> {
    pub programs: Arc<Programs>,
    pub opencode: OpenCode,
    pub services: Services,
    pub native: N,
}

/// For whoever waits for the answer, and does not try again.
fn asked(failure: JobFailure) -> ContractError {
    failure
        .error
        .map_or_else(ContractError::internal, |error| *error)
}

impl<N: Infer> Infer for Person<N> {
    fn embed<'a>(
        &'a self,
        config: &'a AiConfig,
        texts: Vec<String>,
        query: bool,
        cancel: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        match config.embedding_model == NATIVE_EMBEDDING_MODEL {
            true => self.native.embed(config, texts, query, cancel),
            false => Box::pin(self.services.embed(config, texts, cancel)),
        }
    }

    fn extract<'a>(
        &'a self,
        config: &'a AiConfig,
        asked: &'a Extraction,
        cancel: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
        let model = config.extraction_model.as_str();
        let chosen = (model, config.extraction_reasoning_effort.as_str());
        match Program::named(&config.extraction) {
            Some(Program::Cli(cli)) => Box::pin(self.programs.extract(cli, chosen, asked, cancel)),
            Some(Program::OpenCode) => Box::pin(self.opencode.extract(chosen, asked, cancel)),
            None if config.extraction == "deepseek" => {
                Box::pin(self.services.deepseek(config, asked, cancel))
            }
            None => Box::pin(self.services.local(config, asked, cancel)),
        }
    }

    fn pdf_page<'a>(&'a self, data: Vec<u8>, page: u32, cancel: &'a Cancel) -> Reply<'a, PdfPage> {
        self.native.pdf_page(data, page, cancel)
    }
}

impl<N: Engines> Engines for Person<N> {
    fn model(&self, model: LocalModel) -> JsValue {
        self.native.model(model)
    }

    fn install(&self, model: LocalModel) -> Result<JsValue, ContractError> {
        self.native.install(model)
    }

    fn cancel(&self, model: LocalModel) -> Reply<'_, JsValue> {
        self.native.cancel(model)
    }

    fn unload(&self, model: LocalModel) -> Reply<'_, ()> {
        self.native.unload(model)
    }

    fn program<'a>(&'a self, program: Program, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async move {
            Ok(match program {
                Program::OpenCode => self.opencode.status().await,
                Program::Cli(cli) => self.programs.status(cli).await.json(),
            })
        })
    }

    fn test<'a>(
        &'a self,
        program: Program,
        model: &'a str,
        effort: &'a str,
        cancel: &'a Cancel,
    ) -> Reply<'a, JsValue> {
        Box::pin(async move {
            let told = match program {
                Program::OpenCode => self.opencode.test(model, effort, cancel).await,
                Program::Cli(cli) => self.programs.test(cli, model, effort, cancel).await,
            };
            told.map_err(asked)
        })
    }

    fn ollama<'a>(&'a self, url: &'a str, _: &'a Cancel) -> Reply<'a, Vec<OllamaModel>> {
        Box::pin(self.services.models(url))
    }

    fn preferred(&self) -> &'static str {
        self.programs.preferred()
    }
}
