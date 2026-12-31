//! The models of this computer. Each one runs in a process of its own, because a native library
//! that fails takes its process with it, and because its memory only comes back when it ends.

pub mod assets;
pub mod download;
mod kept;
mod media;
pub mod model;
pub mod ocr;
pub mod pdf;
pub mod profile;
pub mod wire;
pub mod worker;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::ai::{
    AiConfig, Embeddings, Extracted, Extraction, Infer, NATIVE_EMBEDDING_MODEL, PdfPage,
};
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program as Cli};
use hub_memory::transcriptions::runtime::{PageUse, PdfText, Tool};
use hub_memory::{JobFailure, Reply};

use assets::{Assets, Kind};
use model::{Model, Shared, unknown};
use ocr::Ocr;
use pdf::Reader;
use profile::Profile;
use wire::{Ask, Told, read_floats};
use worker::Program;

const DIMENSIONS: usize = 768;
const MOST_TEXTS: usize = 64;
const MOST_UNITS: usize = 20_000;

/// Everything that runs here.
#[derive(Clone)]
pub struct Local {
    text: Arc<Model>,
    vision: Arc<Model>,
    audio: Arc<Model>,
    speech: Arc<Model>,
    speech_small: Arc<Model>,
    ocr: Arc<Ocr>,
    languages: Arc<Assets>,
    decoder: Arc<Assets>,
    diarization: Arc<Assets>,
    pdf: Arc<Reader>,
    shared: Arc<Shared>,
}

enum Module<'a> {
    Model(&'a Model),
    Assets(&'a Assets),
}

impl Local {
    /// `memory` is the folder of the memory.
    pub fn new(memory: &Path, shared: Shared) -> Self {
        let shared = Arc::new(shared);
        let model = |profile| Model::new(profile, memory, shared.clone());
        let assets = |kind| Assets::new(kind, memory, shared.clone());
        let languages = assets(Kind::Ocr);
        Self {
            text: model(Profile::Text),
            vision: model(Profile::Vision),
            audio: model(Profile::Audio),
            speech: model(Profile::Speech),
            speech_small: model(Profile::SpeechSmall),
            ocr: Arc::new(Ocr::new(shared.clone(), languages.clone())),
            languages,
            decoder: assets(Kind::Decoder),
            diarization: assets(Kind::Diarization),
            pdf: Arc::new(Reader::new(shared.clone())),
            shared,
        }
    }

    fn program(&self) -> &Program {
        &self.shared.program
    }

    fn module(&self, model: LocalModel) -> Module<'_> {
        match model {
            LocalModel::Embeddings => Module::Model(&self.text),
            LocalModel::Vision => Module::Model(&self.vision),
            LocalModel::Audio => Module::Model(&self.audio),
            LocalModel::Speech => Module::Model(&self.speech),
            LocalModel::SpeechSmall => Module::Model(&self.speech_small),
            LocalModel::Ocr => Module::Assets(&self.languages),
            LocalModel::Decoder => Module::Assets(&self.decoder),
            LocalModel::Diarization => Module::Assets(&self.diarization),
        }
    }

    /// The path of a program of the decoder.
    pub async fn tool(&self, tool: Tool) -> Result<PathBuf, ContractError> {
        self.decoder.executable(tool).await
    }

    /// A page of a document, for whoever reads it whole.
    pub async fn pages(
        &self,
        document: &[u8],
        page: u32,
        wanted: PageUse,
        cancel: &Cancel,
    ) -> Result<PdfText, JobFailure> {
        self.pdf.page(document, page, wanted, cancel).await
    }

    /// Stops the downloads and the processes.
    pub async fn close(&self) {
        for model in [
            &self.text,
            &self.vision,
            &self.audio,
            &self.speech,
            &self.speech_small,
        ] {
            model.close().await;
        }
        for assets in [&self.languages, &self.decoder, &self.diarization] {
            assets.close().await;
        }
        self.ocr.close().await;
        self.pdf.close().await;
    }
}

/// `count` vectors that can be stored.
fn vectors(told: (Told, Vec<Vec<u8>>), count: usize) -> Option<Vec<Vec<f64>>> {
    let (Told::Vectors, blobs) = told else {
        return None;
    };
    let values = read_floats(blobs.first()?).ok()?;
    let sound = values.len() == count * DIMENSIONS && values.iter().all(|value| value.is_finite());
    let one = |vector: &[f32]| vector.iter().map(|value| f64::from(*value)).collect();
    sound.then(|| values.chunks(DIMENSIONS).map(one).collect())
}

impl Infer for Local {
    fn embed<'a>(
        &'a self,
        _: &'a AiConfig,
        texts: Vec<String>,
        query: bool,
        cancel: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        Box::pin(async move {
            let count = texts.len();
            let is_long = |text: &String| hub_js::utf16_len(text) > MOST_UNITS;
            if count == 0 || count > MOST_TEXTS || texts.iter().any(is_long) {
                return Err(unknown("El motor local recibió textos inválido"));
            }
            let told = self.text.ask(Ask::Texts { texts, query }, &[], cancel);
            let vectors = vectors(told.await?, count);
            let invalid = || unknown("EmbeddingGemma 2 devolvió vectores inválidos");
            Ok(Embeddings {
                model: NATIVE_EMBEDDING_MODEL.to_owned(),
                vectors: vectors.ok_or_else(invalid)?,
            })
        })
    }

    fn extract<'a>(
        &'a self,
        _: &'a AiConfig,
        _: &'a Extraction,
        _: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }

    fn pdf_page<'a>(&'a self, data: Vec<u8>, page: u32, cancel: &'a Cancel) -> Reply<'a, PdfPage> {
        Box::pin(async move {
            let wanted = PageUse {
                vision: true,
                ocr: false,
            };
            let failed = |failure: JobFailure| {
                let internal = ContractError::internal;
                failure.error.map_or_else(internal, |error| *error)
            };
            let read = self.pdf.page(&data, page, wanted, cancel).await;
            let read = read.map_err(failed)?;
            Ok(PdfPage {
                image: read.image.ok_or_else(ContractError::internal)?,
                page,
                pages: read.pages,
            })
        })
    }
}

fn absent<T: Send + 'static>() -> Reply<'static, T> {
    Box::pin(async { Err(ContractError::internal()) })
}

/// Only the models: whoever puts this together with the programs asks those for the rest.
impl Engines for Local {
    fn model(&self, model: LocalModel) -> JsValue {
        match self.module(model) {
            Module::Model(model) => model.status(),
            Module::Assets(assets) => assets.status(),
        }
    }

    fn install(&self, model: LocalModel) -> Result<JsValue, ContractError> {
        match self.module(model) {
            Module::Model(model) => model.install(),
            Module::Assets(assets) => assets.install(),
        }
    }

    fn cancel(&self, model: LocalModel) -> Reply<'_, JsValue> {
        Box::pin(async move {
            Ok(match self.module(model) {
                Module::Model(model) => model.cancel().await,
                Module::Assets(assets) => assets.cancel().await,
            })
        })
    }

    fn unload(&self, model: LocalModel) -> Reply<'_, ()> {
        Box::pin(async move {
            if let Module::Model(model) = self.module(model) {
                model.unload().await;
            }
            Ok(())
        })
    }

    fn program<'a>(&'a self, _: Cli, _: &'a Cancel) -> Reply<'a, JsValue> {
        absent()
    }

    fn test<'a>(&'a self, _: Cli, _: &'a str, _: &'a str, _: &'a Cancel) -> Reply<'a, JsValue> {
        absent()
    }

    fn ollama<'a>(&'a self, _: &'a str, _: &'a Cancel) -> Reply<'a, Vec<OllamaModel>> {
        absent()
    }

    fn preferred(&self) -> &'static str {
        "none"
    }
}
