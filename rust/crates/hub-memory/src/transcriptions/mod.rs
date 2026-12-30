//! Transcripts and the audio they come from.

use crate::module::Reply;

pub mod transcript;

/// What the module offers to whoever renews the vectors.
pub trait MediaIndex: Send + Sync {
    /// Queues the audio and the images again when `model` reads them, and tells how many.
    fn rebuild<'a>(&'a self, model: &'a str) -> Reply<'a, usize>;
}
