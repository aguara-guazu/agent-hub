//! The programs and the models that work for the memory, as whoever runs them offers them.

use hub_contracts::ContractError;
use hub_js::JsValue;

use crate::cancel::Cancel;
use crate::clis::Cli;
use crate::module::Reply;

/// A model that is downloaded to this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LocalModel {
    Embeddings,
    Ocr,
    Decoder,
    Vision,
    Audio,
    Speech,
    /// The two that only a recorded meeting needs.
    SpeechSmall,
    Diarization,
}

/// A program of the person, that reads sources with the account they have in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Program {
    OpenCode,
    Cli(Cli),
}

impl Program {
    /// `None` for an engine that is not a program of the person.
    pub fn named(engine: &str) -> Option<Self> {
        match engine {
            "opencode" => Some(Self::OpenCode),
            engine => Cli::named(engine).map(Self::Cli),
        }
    }
}

/// A model that Ollama has.
#[derive(Clone, Debug, Default)]
pub struct OllamaModel {
    pub name: String,
    pub family: String,
}

pub trait Engines: Send + Sync {
    /// As the settings show it. Its `state` is `missing`, `downloading`, `ready` or `error`, and
    /// the last one comes with `error`.
    fn model(&self, model: LocalModel) -> JsValue;

    /// Starts the download, unless it is here or on its way.
    fn install(&self, model: LocalModel) -> Result<JsValue, ContractError>;

    /// Waits until a download in course stops.
    fn cancel(&self, model: LocalModel) -> Reply<'_, JsValue>;

    /// Frees the memory a loaded model takes, until it is used again.
    fn unload(&self, model: LocalModel) -> Reply<'_, ()>;

    /// `installed`, `models` and, when something is missing, a `detail` for the person.
    fn program<'a>(&'a self, program: Program, cancel: &'a Cancel) -> Reply<'a, JsValue>;

    /// Has `model` read an invented text.
    fn test<'a>(
        &'a self,
        program: Program,
        model: &'a str,
        effort: &'a str,
        cancel: &'a Cancel,
    ) -> Reply<'a, JsValue>;

    fn ollama<'a>(&'a self, url: &'a str, cancel: &'a Cancel) -> Reply<'a, Vec<OllamaModel>>;

    /// [`crate::clis::Programs::preferred_engine`] of this computer.
    fn preferred(&self) -> &'static str;
}
