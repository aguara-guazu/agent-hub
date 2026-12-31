//! What runs the local models on a file. `hub-memory` reads the files and runs ffprobe and ffmpeg;
//! whoever implements this runs the models and gives the path of those two programs.

use std::path::{Path, PathBuf};

use crate::cancel::Cancel;
use crate::engines::LocalModel;
use crate::module::{JobFailure, Reply};

/// A program of the decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Ffmpeg,
    Ffprobe,
}

/// What a page is wanted for besides its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageUse {
    pub vision: bool,
    pub ocr: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PdfText {
    /// The pages of the whole document.
    pub pages: u32,
    pub text: String,
    pub needs_ocr: bool,
    /// Present when the use asked for needs it.
    pub image: Option<Vec<u8>>,
}

/// A paragraph read from an image, with its box in pixels of the prepared image.
#[derive(Clone, Debug)]
pub struct Paragraph {
    pub text: String,
    /// From 0 to 100.
    pub confidence: f64,
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Recognized {
    pub width: u32,
    pub height: u32,
    /// `None` when the engine did not lay the page out in blocks.
    pub paragraphs: Option<Vec<Paragraph>>,
    pub text: String,
    /// From 0 to 100.
    pub confidence: f64,
}

#[derive(Clone, Copy, Debug)]
pub enum Embedded<'a> {
    Image(&'a [u8]),
    /// Mono samples at 16 kHz.
    Audio(&'a [f32]),
    Video {
        frames: &'a [Vec<u8>],
        seconds: f64,
    },
}

/// Seconds of a track where somebody speaks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub start: f64,
    pub end: f64,
}

/// Seconds of a track that one voice holds. Voices count from one; zero is nobody in particular.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Turn {
    pub start: f64,
    pub end: f64,
    pub voice: u32,
}

#[derive(Clone, Debug)]
pub struct Voiceprint {
    pub voice: u32,
    pub seconds: f64,
    pub embedding: Vec<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct Diarization {
    pub turns: Vec<Turn>,
    pub voices: Vec<Voiceprint>,
}

/// A phrase of a transcription, in seconds from the start of its samples.
#[derive(Clone, Debug)]
pub struct Chunk {
    pub start: f64,
    pub end: Option<f64>,
    pub text: String,
}

pub trait MediaEngines: Send + Sync {
    fn executable<'a>(&'a self, tool: Tool, cancel: &'a Cancel) -> Reply<'a, PathBuf, JobFailure>;

    /// `page` counts from one. The engine refuses a document without pages or with more than 200,
    /// a page of more than 500,000 characters and a page whose side is not between 0 and 1,000,000.
    /// The caller bounds the text of the whole document.
    fn pdf_text<'a>(
        &'a self,
        data: &'a [u8],
        page: u32,
        wanted: PageUse,
        cancel: &'a Cancel,
    ) -> Reply<'a, PdfText, JobFailure>;

    fn recognize<'a>(
        &'a self,
        image: &'a [u8],
        cancel: &'a Cancel,
    ) -> Reply<'a, Recognized, JobFailure>;

    /// The model of `Image` and `Video` is the visual one, that of `Audio` the sound one.
    fn embed_media<'a>(
        &'a self,
        input: Embedded<'a>,
        cancel: &'a Cancel,
    ) -> Reply<'a, Vec<f64>, JobFailure>;

    /// `samples` are mono at 16 kHz.
    fn transcribe<'a>(
        &'a self,
        model: LocalModel,
        samples: &'a [f32],
        language: &'a str,
        cancel: &'a Cancel,
    ) -> Reply<'a, Vec<Chunk>, JobFailure>;

    /// Frees the memory of a model until it is used again, also when `cancel` already fired.
    fn unload<'a>(&'a self, model: LocalModel, cancel: &'a Cancel) -> Reply<'a, (), JobFailure>;

    /// `pcm` holds mono samples at 16 kHz as little-endian `f32`, here and in the two that follow.
    /// A track a model cannot take fails with status 422.
    fn detect_speech<'a>(
        &'a self,
        pcm: &'a Path,
        cancel: &'a Cancel,
    ) -> Reply<'a, Vec<Region>, JobFailure>;

    /// The turns of each voice, with one voiceprint for each.
    fn diarize<'a>(
        &'a self,
        pcm: &'a Path,
        speech: Option<&'a [Region]>,
        cancel: &'a Cancel,
    ) -> Reply<'a, Diarization, JobFailure>;

    /// The voiceprint of one speaker from those seconds; `None` when they are too few.
    fn voiceprint<'a>(
        &'a self,
        pcm: &'a Path,
        intervals: &'a [(f64, f64)],
        cancel: &'a Cancel,
    ) -> Reply<'a, Option<Vec<f64>>, JobFailure>;
}
