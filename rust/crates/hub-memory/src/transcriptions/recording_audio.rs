//! Rules over 16 kHz mono PCM and the phrases heard in it: windows, energy, attribution of a
//! phrase to a voice, echo of the call in the microphone and merging.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;

use hub_js::JsString;
use icu_normalizer::DecomposingNormalizerBorrowed;
use regress::Regex;

use crate::cancel::Cancel;
use crate::transcriptions::runtime::{Region, Turn};

pub const RATE: usize = 16_000;
pub const WINDOW: usize = 30 * RATE;
/// A window is cut at its quietest point after this many samples.
const WINDOW_MIN: usize = 20 * RATE;
const QUIET_FRAME: usize = 3 * RATE / 10;
const SPEECH_RMS: f64 = 0.002;
const SPEECH_FRAME: usize = RATE / 10;
const MIN_SPEECH: usize = 3 * RATE / 10;
const FRAGMENT_MAX_UNITS: usize = 700;
const FRAGMENT_MAX_GAP: f64 = 2.0;
const ECHO_WINDOW: f64 = 3.0;
const ECHO_WORD_RATIO: f64 = 0.7;

static NOT_A_WORD: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags(r"[^\p{L}\p{N}\s]", "gu").ok());

/// Up to `count` samples from the sample `start`; fewer at the end of the file.
pub fn samples(file: &mut File, start: usize, count: usize) -> io::Result<Vec<f32>> {
    file.seek(SeekFrom::Start(start as u64 * 4))?;
    let mut bytes = Vec::with_capacity(count.min(WINDOW * 2) * 4);
    file.take(count as u64 * 4).read_to_end(&mut bytes)?;
    let (whole, _) = bytes.as_chunks::<4>();
    Ok(whole.iter().map(|four| f32::from_le_bytes(*four)).collect())
}

pub fn rms(samples: &[f32]) -> f64 {
    let sum: f64 = samples.iter().map(|one| f64::from(*one).powi(2)).sum();
    (sum / samples.len().max(1) as f64).sqrt()
}

/// Sustained audible energy, so a click does not send a silent window to the model.
pub fn has_speech_energy(samples: &[f32]) -> bool {
    let mut audible = 0;
    for frame in samples.chunks(SPEECH_FRAME) {
        if rms(frame) > SPEECH_RMS {
            audible += frame.len();
        }
        if audible >= MIN_SPEECH {
            return true;
        }
    }
    false
}

/// Sample index of the quietest frame in the tail of a full window.
pub fn quiet_cut(samples: &[f32]) -> usize {
    let (mut best, mut lowest) = (samples.len(), f64::INFINITY);
    let mut start = WINDOW_MIN;
    while start + QUIET_FRAME <= samples.len() {
        let level = rms(&samples[start..start + QUIET_FRAME]);
        if level < lowest {
            (best, lowest) = (start + QUIET_FRAME / 2, level);
        }
        start += QUIET_FRAME;
    }
    best
}

/// Regions of speech joined across short pauses into windows of at most 30 seconds.
pub fn speech_windows(regions: &[Region], duration: f64) -> Vec<Region> {
    let mut windows: Vec<Region> = Vec::new();
    for speech in regions {
        let mut start = (speech.start - 0.15).max(0.0);
        let end = (speech.end + 0.15).min(duration);
        if let Some(last) = windows.last_mut() {
            if start - last.end <= 3.0 && end - last.start <= 30.0 {
                last.end = last.end.max(end);
                continue;
            }
            start = start.max(last.end);
        }
        while end > start {
            let to = end.min(start + 30.0);
            windows.push(Region { start, end: to });
            start = to;
        }
    }
    windows
}

/// Whether the microphone holds the sound of the call, at any gain or polarity and with up to half
/// a second of delay, in three windows of three seconds.
pub fn playback_in_microphone(mic: &Path, system: &Path, cancel: &Cancel) -> io::Result<bool> {
    const BLOCK: usize = 3 * RATE;
    const SEARCH: usize = RATE / 2;
    const STEP: usize = 8;
    let length = |path: &Path| path.metadata().map(|found| found.len() as usize / 4);
    let total = length(mic)?.min(length(system)?);
    let (mut a, mut b) = (File::open(mic)?, File::open(system)?);
    let (mut matches, mut position) = (0, SEARCH);
    let floor = (BLOCK / STEP) as f64 * 1e-8;
    while position + BLOCK + SEARCH < total && !cancel.is_cancelled() {
        let x = samples(&mut a, position, BLOCK)?;
        let y = samples(&mut b, position - SEARCH, BLOCK + 2 * SEARCH)?;
        position += BLOCK;
        let at =
            |signal: &[f32], index: usize| signal.get(index).map_or(0.0, |one| f64::from(*one));
        let xx: f64 = (0..x.len()).step_by(STEP).map(|i| at(&x, i).powi(2)).sum();
        if xx < floor {
            continue;
        }
        let mut best: f64 = 0.0;
        for lag in (0..=2 * SEARCH).step_by(STEP) {
            let (mut xy, mut yy) = (0.0, 0.0);
            for i in (0..x.len()).step_by(STEP) {
                let v = at(&y, i + lag);
                xy += at(&x, i) * v;
                yy += v * v;
            }
            if yy > floor {
                best = best.max(xy.abs() / (xx * yy).sqrt());
            }
        }
        if best > 0.25 {
            matches += 1;
            if matches >= 3 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[derive(Clone, Debug)]
pub struct Phrase {
    pub start: f64,
    pub end: f64,
    pub text: JsString,
}

/// The voice of a phrase, with the phrase trimmed to its turns. A phrase that two voices share is
/// kept whole and given to neither.
pub fn attribute(phrase: &Phrase, turns: &[Turn]) -> (Phrase, Option<u32>) {
    let mut overlap: Vec<(u32, f64)> = Vec::new();
    let mut nearest: Option<(u32, f64)> = None;
    for turn in turns {
        let shared = phrase.end.min(turn.end) - phrase.start.max(turn.start);
        if shared > 0.0 {
            match overlap.iter_mut().find(|(voice, _)| *voice == turn.voice) {
                Some((_, seconds)) => *seconds += shared,
                None => overlap.push((turn.voice, shared)),
            }
        } else if nearest.is_none_or(|(_, distance)| -shared < distance) {
            nearest = Some((turn.voice, -shared));
        }
    }
    let whole = |voice| (phrase.clone(), voice);
    let mut sorted = overlap.clone();
    sorted.sort_by(|a, b| b.1.total_cmp(&a.1));
    let Some(&(voice, _)) = sorted.first() else {
        let near = nearest.filter(|(voice, distance)| *distance <= 1.0 && *voice > 0);
        return whole(near.map(|(voice, _)| voice));
    };
    if voice == 0 {
        return whole(None);
    }
    let mixed = overlap.iter().any(|&(other, seconds)| {
        let allowed = match other {
            0 => 0.5_f64.max((phrase.end - phrase.start) * 0.2),
            _ => 0.25,
        };
        other != voice && seconds > allowed
    });
    if mixed {
        return whole(None);
    }
    let own = turns
        .iter()
        .filter(|turn| turn.voice == voice && turn.end > phrase.start && turn.start < phrase.end);
    let (mut first, mut last) = (f64::INFINITY, f64::NEG_INFINITY);
    for turn in own {
        (first, last) = (first.min(turn.start), last.max(turn.end));
    }
    let start = phrase.start.max(first);
    let end = start.max(phrase.end.min(last));
    let text = phrase.text.clone();
    (Phrase { start, end, text }, Some(voice))
}

fn words(text: &JsString) -> Vec<String> {
    let text = String::from_utf16_lossy(text.units()).to_lowercase();
    let mut plain = DecomposingNormalizerBorrowed::new_nfkd()
        .normalize(&text)
        .into_owned();
    if let Some(pattern) = &*NOT_A_WORD {
        let found: Vec<_> = pattern.find_iter(&plain).map(|one| one.range()).collect();
        for range in found.into_iter().rev() {
            plain.replace_range(range, " ");
        }
    }
    plain.split_whitespace().map(str::to_owned).collect()
}

/// A microphone phrase that repeats what the call says at the same moment.
pub fn is_echo(phrase: &Phrase, remote: &[Phrase]) -> bool {
    let own = words(&phrase.text);
    if own.is_empty() {
        return true;
    }
    let pool: std::collections::HashSet<String> = remote
        .iter()
        .filter(|other| {
            other.end >= phrase.start - ECHO_WINDOW && other.start <= phrase.end + ECHO_WINDOW
        })
        .flat_map(|other| words(&other.text))
        .collect();
    let shared = own.iter().filter(|word| pool.contains(*word)).count();
    own.len() >= 3 && shared as f64 / own.len() as f64 >= ECHO_WORD_RATIO
}

#[derive(Clone, Debug)]
pub struct Spoken {
    pub phrase: Phrase,
    pub track: &'static str,
    /// `None` when nobody could be told apart; `Some(0)` is who records.
    pub voice: Option<u32>,
    /// Only what the microphone heard during a call says whether it is the owner's.
    pub owner: Option<bool>,
}

/// Phrases in the order they began, joining the consecutive ones of the same voice.
pub fn merge(mut phrases: Vec<Spoken>) -> Vec<Spoken> {
    phrases.sort_by(|a, b| a.phrase.start.total_cmp(&b.phrase.start));
    let mut merged: Vec<Spoken> = Vec::new();
    for next in phrases {
        if let Some(last) = merged.last_mut()
            && last.track == next.track
            && last.voice == next.voice
            && last.owner == next.owner
            && next.phrase.start - last.phrase.end <= FRAGMENT_MAX_GAP
            && last.phrase.text.units().len() + next.phrase.text.units().len() < FRAGMENT_MAX_UNITS
        {
            let mut units = last.phrase.text.units().to_vec();
            units.push(u16::from(b' '));
            units.extend_from_slice(next.phrase.text.units());
            last.phrase.text = JsString::from_units(units);
            last.phrase.end = last.phrase.end.max(next.phrase.end);
        } else {
            merged.push(next);
        }
    }
    merged
}
