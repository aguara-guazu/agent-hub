//! What the models do with the files of the person and with what is recorded.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_memory::cancel::Cancel;
use hub_memory::engines::LocalModel;
use hub_memory::transcriptions::runtime::{
    Chunk, Diarization, Embedded, MediaEngines, PageUse, Paragraph, PdfText, Recognized, Region,
    Tool, Turn, Voiceprint,
};
use hub_memory::{JobFailure, Reply};
use tokio::time::timeout;

use crate::assets::{EMBEDDING, SEGMENTATION, SPEECH_DETECTION};
use crate::model::unknown;
use crate::wire::{Ask, Layout, Part, Phrase, Role, Told, doubles, floats, read_doubles};
use crate::worker::{Broken, Worker};
use crate::{Local, Module, vectors};

/// Of one image and of a frame.
const MOST_BYTES: usize = 64 * 1024 * 1024;
const MOST_FRAMES: usize = 360;
const MOST_VIDEO: usize = 512 * 1024 * 1024;
const MOST_SECONDS: f64 = 30.0 * 60.0;
const MOST_SAMPLES: usize = 30 * 16_000;
const MOST_LANGUAGE: usize = 20;

fn refused(what: &str) -> JobFailure {
    unknown(format!("El motor local recibió {what} inválido"))
}

fn is_file(bytes: &[u8]) -> bool {
    (1..=MOST_BYTES).contains(&bytes.len())
}

fn is_video(frames: &[Vec<u8>], seconds: f64) -> bool {
    (1..=MOST_FRAMES).contains(&frames.len())
        && seconds > 0.0
        && seconds <= MOST_SECONDS
        && frames.iter().all(|frame| is_file(frame))
        && frames.iter().map(Vec::len).sum::<usize>() <= MOST_VIDEO
}

fn heard(samples: &[f32]) -> Result<Vec<u8>, JobFailure> {
    let sound = (1..=MOST_SAMPLES).contains(&samples.len())
        && samples.iter().all(|sample| sample.is_finite());
    sound
        .then(|| floats(samples.iter().copied()))
        .ok_or_else(|| refused("audio"))
}

fn chunk(phrase: Phrase) -> Option<Chunk> {
    Some(Chunk {
        start: phrase.start?,
        end: phrase.end,
        text: phrase.text,
    })
}

/// An analysis of a whole recording, in a process of its own that ends with it.
struct Analysis {
    name: &'static str,
    /// The files that it uses, which are checked before.
    models: &'static [&'static str],
    most: Duration,
}

const DETECTING: Analysis = Analysis {
    name: "Detección de habla",
    models: &[SPEECH_DETECTION],
    most: Duration::from_secs(10 * 60),
};
const TELLING_APART: Analysis = Analysis {
    name: "Separación de voces",
    models: &[SEGMENTATION, EMBEDDING],
    most: Duration::from_secs(30 * 60),
};
const UNREAD: &str = "la respuesta no es válida";

impl Analysis {
    fn failed(&self, why: &str) -> JobFailure {
        ContractError::new(422, format!("{}: {why}", self.name)).into()
    }
}

fn told_apart((told, blobs): (Told, Vec<Vec<u8>>)) -> Option<Diarization> {
    let Told::Voices { count } = told else {
        return None;
    };
    let [turns, voices] = blobs.as_slice() else {
        return None;
    };
    let (turns, voices) = (read_doubles(turns).ok()?, read_doubles(voices).ok()?);
    let (turns, _) = turns.as_chunks::<3>();
    let turn = |[start, end, voice]: &[f64; 3]| Turn {
        start: *start,
        end: *end,
        voice: *voice as u32,
    };
    let values = voices.len().checked_div(count).unwrap_or(1);
    let voices = voices.chunks(values).zip(1..).map(|(values, voice)| {
        let (seconds, embedding) = values.split_first()?;
        Some(Voiceprint {
            voice,
            seconds: *seconds,
            embedding: embedding.to_vec(),
        })
    });
    Some(Diarization {
        turns: turns.iter().map(turn).collect(),
        voices: voices.collect::<Option<_>>()?,
    })
}

impl Local {
    async fn voices(
        &self,
        analysis: &Analysis,
        ask: Ask,
        spans: Option<Vec<u8>>,
        cancel: &Cancel,
    ) -> Result<(Told, Vec<Vec<u8>>), JobFailure> {
        let work = async {
            let mut folder = PathBuf::new();
            for model in analysis.models {
                folder = self.diarization.verified(model).await?;
                folder.pop();
            }
            let blobs: Vec<&[u8]> = spans.iter().map(Vec::as_slice).collect();
            let work = async {
                let mut worker = Worker::start(self.program(), Role::Voices, &folder).await?;
                worker.ask(&ask, &blobs).await
            };
            match timeout(analysis.most, work).await {
                Ok(Ok(told)) => Ok(told),
                Err(_) => Err(analysis.failed("se agotó el tiempo de espera")),
                Ok(Err(Broken::Refused(why) | Broken::Unstarted(why))) => {
                    Err(analysis.failed(&why))
                }
                Ok(Err(Broken::Left(code))) => {
                    let code = code.map_or_else(|| "null".to_owned(), |code| code.to_string());
                    Err(analysis.failed(&format!("el proceso se cerró ({code})")))
                }
            }
        };
        let cancelled = || {
            let message = format!("{}: cancelado", analysis.name);
            JobFailure::from(ContractError::new(499, message))
        };
        cancel.or(work).await.ok_or_else(cancelled)?
    }
}

impl MediaEngines for Local {
    fn executable<'a>(&'a self, tool: Tool, cancel: &'a Cancel) -> Reply<'a, PathBuf, JobFailure> {
        Box::pin(async move {
            let path = cancel.or(self.decoder.executable(tool)).await;
            Ok(path.ok_or_else(JobFailure::default)??)
        })
    }

    fn pdf_text<'a>(
        &'a self,
        data: &'a [u8],
        page: u32,
        wanted: PageUse,
        cancel: &'a Cancel,
    ) -> Reply<'a, PdfText, JobFailure> {
        Box::pin(self.pdf.page(data, page, wanted, cancel))
    }

    fn recognize<'a>(
        &'a self,
        image: &'a [u8],
        cancel: &'a Cancel,
    ) -> Reply<'a, Recognized, JobFailure> {
        Box::pin(async move {
            let read = self.ocr.read(image, Layout::Document, cancel).await?;
            let paragraph = |part: Part| {
                let [x0, y0, x1, y1] = part.area.map(f64::from);
                Paragraph {
                    text: part.text,
                    confidence: part.confidence,
                    x0,
                    y0,
                    x1,
                    y1,
                }
            };
            Ok(Recognized {
                width: read.width as u32,
                height: read.height as u32,
                paragraphs: Some(read.parts.into_iter().map(paragraph).collect()),
                text: read.text,
                confidence: read.confidence,
            })
        })
    }

    fn embed_media<'a>(
        &'a self,
        input: Embedded<'a>,
        cancel: &'a Cancel,
    ) -> Reply<'a, Vec<f64>, JobFailure> {
        Box::pin(async move {
            let told = match input {
                Embedded::Image(image) => {
                    if !is_file(image) {
                        return Err(refused("imagen"));
                    }
                    self.vision.ask(Ask::Image, &[image], cancel).await?
                }
                Embedded::Video { frames, seconds } => {
                    if !is_video(frames, seconds) {
                        return Err(refused("video"));
                    }
                    let frames: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
                    self.vision.ask(Ask::Video, &frames, cancel).await?
                }
                Embedded::Audio(samples) => {
                    let samples = heard(samples)?;
                    self.audio.ask(Ask::Audio, &[&samples], cancel).await?
                }
            };
            let vector = vectors(told, 1).and_then(|mut vectors| vectors.pop());
            vector.ok_or_else(|| unknown("Embedding multimedia inválido"))
        })
    }

    fn transcribe<'a>(
        &'a self,
        model: LocalModel,
        samples: &'a [f32],
        language: &'a str,
        cancel: &'a Cancel,
    ) -> Reply<'a, Vec<Chunk>, JobFailure> {
        Box::pin(async move {
            let samples = heard(samples)?;
            if !(1..=MOST_LANGUAGE).contains(&hub_js::utf16_len(language)) {
                return Err(refused("idioma"));
            }
            let speech = match model {
                LocalModel::SpeechSmall => &self.speech_small,
                _ => &self.speech,
            };
            let ask = Ask::Speech {
                language: language.to_owned(),
            };
            let phrases = match speech.ask(ask, &[&samples], cancel).await? {
                (Told::Speech(phrases), _) => phrases.into_iter().map(chunk).collect(),
                _ => None,
            };
            phrases.ok_or_else(|| refused("transcripción"))
        })
    }

    fn unload<'a>(&'a self, model: LocalModel, _: &'a Cancel) -> Reply<'a, (), JobFailure> {
        Box::pin(async move {
            if let Module::Model(model) = self.module(model) {
                model.unload().await;
            }
            Ok(())
        })
    }

    fn detect_speech<'a>(
        &'a self,
        pcm: &'a Path,
        cancel: &'a Cancel,
    ) -> Reply<'a, Vec<Region>, JobFailure> {
        Box::pin(async move {
            let ask = Ask::Speaking {
                pcm: pcm.to_owned(),
            };
            let told = self.voices(&DETECTING, ask, None, cancel).await?;
            let spans = match told {
                (Told::Spans, blobs) => blobs.first().and_then(|blob| read_doubles(blob).ok()),
                _ => None,
            };
            let spans = spans.ok_or_else(|| DETECTING.failed(UNREAD))?;
            let (spans, _) = spans.as_chunks::<2>();
            let region = |[start, end]: &[f64; 2]| Region {
                start: *start,
                end: *end,
            };
            Ok(spans.iter().map(region).collect())
        })
    }

    fn diarize<'a>(
        &'a self,
        pcm: &'a Path,
        speech: Option<&'a [Region]>,
        cancel: &'a Cancel,
    ) -> Reply<'a, Diarization, JobFailure> {
        Box::pin(async move {
            let speech = speech.map(|speech| {
                let ends = speech.iter().flat_map(|region| [region.start, region.end]);
                doubles(ends)
            });
            let ask = Ask::Voices {
                pcm: pcm.to_owned(),
            };
            let told = self.voices(&TELLING_APART, ask, speech, cancel).await?;
            told_apart(told).ok_or_else(|| TELLING_APART.failed(UNREAD))
        })
    }

    fn voiceprint<'a>(
        &'a self,
        pcm: &'a Path,
        intervals: &'a [(f64, f64)],
        cancel: &'a Cancel,
    ) -> Reply<'a, Option<Vec<f64>>, JobFailure> {
        Box::pin(async move {
            if intervals.is_empty() {
                return Ok(None);
            }
            let spans = doubles(intervals.iter().flat_map(|(start, end)| [*start, *end]));
            let ask = Ask::Voice {
                pcm: pcm.to_owned(),
            };
            let told = self.voices(&TELLING_APART, ask, Some(spans), cancel);
            let told = told_apart(told.await?).ok_or_else(|| TELLING_APART.failed(UNREAD))?;
            Ok(told.voices.into_iter().next().map(|voice| voice.embedding))
        })
    }
}
