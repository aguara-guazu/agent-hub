//! Transcripts and the audio they come from.

use hub_js::JsValue;
use hub_store::Transaction;

use crate::error::Result;
use crate::module::Reply;

pub mod analysis;
pub mod media;
pub mod naming;
pub mod operations;
pub mod process;
pub mod processing;
pub mod recording;
pub mod recording_audio;
pub mod recordings;
pub mod runtime;
pub mod settings;
pub mod transcript;
pub mod upcoming;
pub mod voices;

/// What the module offers to whoever renews the vectors, and to whoever starts a work session.
pub trait MediaIndex: Send + Sync {
    /// Queues the audio and the images again when `model` reads them, and tells how many.
    fn rebuild<'a>(&'a self, model: &'a str) -> Reply<'a, usize>;
    /// The properties that say what can be done with a recording, an image or a PDF.
    fn capabilities(&self, sql: &Transaction<'_>) -> Result<JsValue>;
}
