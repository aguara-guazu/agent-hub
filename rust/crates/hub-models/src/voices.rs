//! Where somebody speaks in a recording, who does and how each voice is, over a file of samples.

mod groups;
mod native;

use std::fs::File;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use hub_infer::wire::{Ask, Told, doubles, read_doubles, read_floats};

use crate::library::told;
use crate::sound::RATE;
use crate::{Answer, Failure, Model};

use groups::{Piece, Print, Segment, Span};
use native::{Diarizer, Extractor, Sherpa};

/// Seconds of a voice that are listened to; more take longer and hardly change it.
const LISTENED: usize = 90;
/// Seconds that are listened to at once.
const AT_ONCE: usize = 10;
const LEAST_OF_A_VOICE: f64 = 2.0;
const LEAST_OF_A_PIECE: f64 = 1.0;
/// From here two pieces are of the same voice.
const ALIKE: f64 = 0.55;
/// Samples the detector takes each time.
const STEP: usize = 512;

pub struct Voices {
    sherpa: Sherpa,
    models: PathBuf,
}

struct Track {
    file: File,
    length: usize,
}

/// Each piece with the number of its voice, and the voices.
type Heard = (Vec<(Piece, u32)>, Vec<Voice>);

struct Voice {
    seconds: f64,
    embedding: Vec<f64>,
}

impl Track {
    fn open(path: &Path) -> Result<Self, Failure> {
        let file = File::open(path).map_err(told)?;
        let length = file.metadata().map_err(told)?.len() / 4;
        let length = usize::try_from(length).map_err(told)?;
        Ok(Self { file, length })
    }

    fn read(&mut self, first: usize, count: usize) -> Result<Vec<f32>, Failure> {
        let mut bytes = vec![0; count * 4];
        let place = SeekFrom::Start(first as u64 * 4);
        self.file.seek(place).map_err(told)?;
        self.file
            .read_exact(&mut bytes)
            .map_err(|error| match error.kind() {
                ErrorKind::UnexpectedEof => "La pista PCM terminó antes de tiempo".to_owned(),
                _ => told(error),
            })?;
        read_floats(&bytes).map_err(told)
    }

    /// The longest of `spans`, up to what is listened to of a voice.
    fn excerpt(&mut self, spans: &[Span]) -> Result<Vec<f32>, Failure> {
        let mut longest = spans.to_vec();
        longest.sort_by(|a, b| (b.end - b.start).total_cmp(&(a.end - a.start)));
        let mut joined = Vec::new();
        for span in longest {
            let left = (LISTENED * RATE).saturating_sub(joined.len());
            if left == 0 {
                break;
            }
            let from = (span.start * RATE as f64).floor().max(0.0) as usize;
            let to = (span.end * RATE as f64).ceil().max(0.0) as usize;
            let to = to.min(self.length).min(from + left);
            if to > from {
                joined.extend(self.read(from, to - from)?);
            }
        }
        Ok(joined)
    }
}

fn normalized(vector: impl Iterator<Item = f32> + Clone) -> Vec<f64> {
    let vector = vector.map(f64::from);
    let norm = vector.clone().map(|value| value * value).sum::<f64>();
    let norm = Some(norm.sqrt()).filter(|norm| *norm != 0.0).unwrap_or(1.0);
    vector.map(|value| value / norm).collect()
}

/// The part of `spans` that is inside of `speech`.
fn inside(spans: &[Span], speech: &[Span]) -> Vec<Span> {
    let both = |span: Span| {
        speech.iter().filter_map(move |speech| {
            let start = span.start.max(speech.start);
            let end = span.end.min(speech.end);
            (end > start).then_some(Span { start, end })
        })
    };
    spans.iter().copied().flat_map(both).collect()
}

/// How the voice of `spans` is, unless it says less than `least` seconds.
fn voice(
    extractor: &Extractor<'_>,
    track: &mut Track,
    spans: &[Span],
    speech: Option<&[Span]>,
    least: f64,
) -> Result<Option<Voice>, Failure> {
    let spans = match speech {
        Some(speech) => inside(spans, speech),
        None => spans.to_vec(),
    };
    let samples = track.excerpt(&spans)?;
    let least = least * RATE as f64;
    if samples.is_empty() || (samples.len() as f64) < least {
        return Ok(None);
    }
    // In even parts: the last one could be too short for the model.
    let count = samples.len().div_ceil(AT_ONCE * RATE);
    let mut combined: Vec<f32> = Vec::new();
    let mut used = 0;
    for part in samples.chunks(samples.len().div_ceil(count)) {
        let Some(vector) = extractor.voice(part)? else {
            continue;
        };
        combined.resize(vector.len(), 0.0);
        for (sum, value) in combined.iter_mut().zip(normalized(vector.iter().copied())) {
            *sum = (f64::from(*sum) + value * part.len() as f64) as f32;
        }
        used += part.len();
    }
    Ok((used > 0 && used as f64 >= least).then(|| Voice {
        seconds: spans
            .iter()
            .fold(0.0, |sum, span| sum + span.end - span.start),
        embedding: normalized(combined.into_iter()),
    }))
}

impl Voices {
    pub fn load(libraries: &Path, models: &Path) -> Result<Self, Failure> {
        Ok(Self {
            sherpa: Sherpa::load(&libraries.join("voices"))?,
            models: models.to_owned(),
        })
    }

    fn speaking(&self, pcm: &Path) -> Result<Vec<Span>, Failure> {
        let detector = self.sherpa.detector(&self.models)?;
        let mut track = Track::open(pcm)?;
        let mut spans = Vec::new();
        let mut drain = || {
            while let Some((start, count)) = detector.next() {
                let seconds = |sample: f64| sample / RATE as f64;
                spans.push(Span {
                    start: seconds(start),
                    end: seconds(start + count),
                });
            }
        };
        let mut first = 0;
        while first < track.length {
            let count = STEP.min(track.length - first);
            detector.hear(&track.read(first, count)?);
            drain();
            first += count;
        }
        detector.flush();
        drain();
        Ok(spans)
    }

    fn segments(
        diarizer: &Diarizer<'_>,
        track: &mut Track,
        speech: Option<&[Span]>,
    ) -> Result<Vec<Segment>, Failure> {
        let duration = track.length as f64 / RATE as f64;
        groups::segments(duration, speech, |from, to| {
            let sample = |time: f64| (time * RATE as f64 + 0.5).floor() as usize;
            let (from, to) = (sample(from), sample(to));
            diarizer.segments(&track.read(from, to - from)?)
        })
    }

    /// The pieces, each one with its voice, and how the voices are.
    fn voices(&self, pcm: &Path, speech: Option<&[Span]>) -> Result<Heard, Failure> {
        let mut track = Track::open(pcm)?;
        let extractor = self.sherpa.extractor(&self.models)?;
        let diarizer = self.sherpa.diarizer(&self.models)?;
        let segments = Self::segments(&diarizer, &mut track, speech)?;
        // Who the library says that speaks tells where a voice ends, but one of its voices may
        // hold two people: they are told apart again, by what each one says between two pauses.
        let spoken = match speech {
            Some(speech) => speech.to_vec(),
            None => groups::joined(&segments),
        };
        let pieces = groups::pieces(&segments, &spoken);
        let mut prints = Vec::new();
        for (index, piece) in pieces.iter().enumerate() {
            if piece.overlap {
                continue;
            }
            let span = [piece.span];
            let found = voice(&extractor, &mut track, &span, speech, LEAST_OF_A_PIECE)?;
            prints.extend(found.map(|Voice { seconds, embedding }| Print {
                index,
                seconds,
                embedding,
            }));
        }
        let mut groups = groups::alike(prints, ALIKE);
        groups.retain(|group| group.seconds >= LEAST_OF_A_VOICE);
        groups.sort_by_key(|group| group.indices.iter().min().copied());
        let mut pieces: Vec<(Piece, u32)> = pieces.into_iter().map(|piece| (piece, 0)).collect();
        let mut voices = Vec::with_capacity(groups.len());
        for (group, number) in groups.into_iter().zip(1..) {
            for index in group.indices {
                if let Some((_, voice)) = pieces.get_mut(index) {
                    *voice = number;
                }
            }
            voices.push(Voice {
                seconds: group.seconds,
                embedding: group.embedding,
            });
        }
        Ok((pieces, voices))
    }
}

fn spans(blob: &[u8]) -> Result<Vec<Span>, Failure> {
    let numbers = read_doubles(blob).map_err(told)?;
    let (pairs, _) = numbers.as_chunks::<2>();
    let pairs = pairs.iter().map(|[start, end]| Span {
        start: *start,
        end: *end,
    });
    Ok(pairs.collect())
}

fn written(voices: Vec<Voice>) -> Vec<u8> {
    doubles(
        voices
            .into_iter()
            .flat_map(|voice| std::iter::once(voice.seconds).chain(voice.embedding)),
    )
}

impl Model for Voices {
    fn answer(&mut self, ask: Ask, blobs: Vec<Vec<u8>>) -> Answer {
        let given = blobs.first().map(|blob| spans(blob)).transpose()?;
        match ask {
            Ask::Speaking { pcm } => {
                let spans = self.speaking(&pcm)?;
                let spans = spans.into_iter().flat_map(|span| [span.start, span.end]);
                Ok((Told::Spans, vec![doubles(spans)]))
            }
            Ask::Voices { pcm } => {
                let (pieces, voices) = self.voices(&pcm, given.as_deref())?;
                let count = voices.len();
                let turns = pieces
                    .into_iter()
                    .flat_map(|(piece, voice)| [piece.span.start, piece.span.end, voice.into()]);
                Ok((
                    Told::Voices { count },
                    vec![doubles(turns), written(voices)],
                ))
            }
            Ask::Voice { pcm } => {
                let extractor = self.sherpa.extractor(&self.models)?;
                let spans = given.unwrap_or_default();
                let mut track = Track::open(&pcm)?;
                let found = voice(&extractor, &mut track, &spans, None, LEAST_OF_A_VOICE)?;
                let count = usize::from(found.is_some());
                let voices = found.into_iter().collect();
                Ok((Told::Voices { count }, vec![Vec::new(), written(voices)]))
            }
            _ => Err("El motor local recibió audio inválido".to_owned()),
        }
    }
}
