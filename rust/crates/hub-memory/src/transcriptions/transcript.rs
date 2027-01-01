//! Splitting a text into fragments. Cuts count UTF-16 units: the key of a stored version depends on
//! where each one falls.

use std::sync::LazyLock;

use hub_contracts::memory::{is_space, trimmed};
use hub_js::{JsString, JsValue};
use regress::Regex;

use crate::data::{Data, js};

/// A fragment before it is stored.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Part {
    pub text: JsString,
    pub external_id: Option<String>,
    pub speaker: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub offset_ms: Option<f64>,
    pub project_ids: Option<Vec<String>>,
    pub metadata: Data,
}

impl Part {
    fn new(text: JsString) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }

    /// The fragment as the key of the version sees it.
    pub fn value(&self) -> JsValue {
        let mut entries = vec![("text".into(), JsValue::String(self.text.clone()))];
        for (key, value) in [
            ("external_id", &self.external_id),
            ("speaker", &self.speaker),
            ("start_time", &self.start_time),
            ("end_time", &self.end_time),
        ] {
            if let Some(value) = value {
                entries.push((key.into(), js(value.as_str())));
            }
        }
        if let Some(offset) = self.offset_ms {
            entries.push(("offset_ms".into(), JsValue::Number(offset)));
        }
        if let Some(projects) = &self.project_ids {
            entries.push(("project_ids".into(), js(projects.clone())));
        }
        entries.push(("metadata".into(), self.metadata.value().clone()));
        JsValue::Object(entries)
    }
}

/// Characters removed by `trim` are single units.
fn trim(units: &[u16]) -> &[u16] {
    let space =
        |unit: &u16| char::from_u32(u32::from(*unit)).is_some_and(hub_contracts::memory::is_space);
    let start = units.iter().take_while(|unit| space(unit)).count();
    let kept = units.get(start..).unwrap_or_default();
    let end = kept.iter().rev().take_while(|unit| space(unit)).count();
    kept.get(..kept.len() - end).unwrap_or_default()
}

pub fn split_text(text: &str, size: usize) -> Vec<Part> {
    split_units(&text.encode_utf16().collect::<Vec<_>>(), size)
}

fn split_units(text: &[u16], size: usize) -> Vec<Part> {
    const RETURN: u16 = 13;
    const NEWLINE: u16 = 10;
    let part = |units: &[u16]| Part::new(JsString::from_units(units.to_vec()));
    let mut out = Vec::new();
    let mut pending: Vec<u16> = Vec::new();
    // Blank lines pile up in `pending`: looking for text in all of it at every line is quadratic.
    let mut written = false;
    let flush = |pending: &mut Vec<u16>, written: &mut bool, out: &mut Vec<Part>| {
        if *written {
            out.push(part(trim(pending)));
            pending.clear();
            *written = false;
        }
    };
    let mut lines = text.split(|unit| *unit == NEWLINE).peekable();
    while let Some(line) = lines.next() {
        let ended = lines.peek().is_some();
        let line = line
            .strip_suffix(&[RETURN])
            .filter(|_| ended)
            .unwrap_or(line);
        if pending.len() + line.len() > size {
            flush(&mut pending, &mut written, &mut out);
        }
        for piece in line.chunks(size) {
            if piece.len() == size {
                out.push(part(piece));
            } else {
                written |= !trim(piece).is_empty();
                pending.extend(piece);
                pending.push(NEWLINE);
            }
        }
    }
    flush(&mut pending, &mut written, &mut out);
    out
}

type Pattern = LazyLock<Option<Regex>>;

static BLANK_LINE: Pattern = LazyLock::new(|| Regex::new(r"\n\s*\n").ok());
static TIMES: Pattern = LazyLock::new(|| {
    Regex::new(r"(\d{1,2}:\d{2}(?::\d{2})?[.,]\d{3})\s*-->\s*(\d{1,2}:\d{2}(?::\d{2})?[.,]\d{3})")
        .ok()
});
static CAPTION_SPEAKER: Pattern = LazyLock::new(|| Regex::new(r"^([^:\n]{1,120}):\s").ok());
static SPEAKER_LINE: Pattern = LazyLock::new(|| {
    Regex::new(r"^\s*(?:\[?(\d{1,2}:\d{2}(?::\d{2})?)\]?\s*[-–]?\s*)?([^:\n]{1,120}):\s+(.+)$").ok()
});

/// Group `index` of every match, 0 being the whole match.
fn groups<'t, const N: usize>(pattern: &Pattern, text: &'t str) -> Option<[Option<&'t str>; N]> {
    let found = pattern.as_ref()?.find(text)?;
    Some(std::array::from_fn(|index| text.get(found.group(index)?)))
}

/// The text between the matches.
fn split<'t>(pattern: &Pattern, text: &'t str) -> Vec<&'t str> {
    let mut pieces = Vec::new();
    let mut from = 0;
    for found in pattern.iter().flat_map(|pattern| pattern.find_iter(text)) {
        pieces.extend(text.get(from..found.start()));
        from = found.end();
    }
    pieces.extend(text.get(from..));
    pieces
}

fn milliseconds(clock: &str) -> f64 {
    let clock = clock.replacen(',', ".", 1);
    let part = |part: &str| part.parse::<f64>().unwrap_or(f64::NAN);
    let seconds = clock
        .split(':')
        .map(part)
        .fold(0.0, |total, n| total * 60.0 + n);
    (seconds * 1000.0 + 0.5).floor()
}

// What follows is read by hand: as patterns each one takes quadratic time over a line made for it,
// and anyone who shares a file or a meeting chooses its content.

/// `\d+:\d+.*-->`.
fn is_timed(line: &str) -> bool {
    line.split(['\r', '\u{2028}', '\u{2029}']).any(|piece| {
        let clock = piece.as_bytes().windows(3).position(|found| {
            found[0].is_ascii_digit() && found[1] == b':' && found[2].is_ascii_digit()
        });
        clock.is_some_and(|at| piece[at + 3..].contains("-->"))
    })
}

/// The group of `<v\s+([^>]+)>`.
fn voice(text: &str) -> Option<&str> {
    for (at, opening) in text.match_indices("<v") {
        let rest = &text[at + opening.len()..];
        if !rest.starts_with(is_space) {
            continue;
        }
        // Without a `>` here, none of the later ones closes either.
        let inside = &rest[..rest.find('>')?];
        let name = inside.trim_start_matches(is_space);
        if !name.is_empty() {
            return Some(name);
        }
        // Only spaces: the group takes the last one and `\s+` the others.
        if let Some((last, _)) = inside.char_indices().next_back()
            && last > 0
        {
            return Some(&inside[last..]);
        }
    }
    None
}

/// The text without what matches `<[^>]*>`.
fn untagged(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, tagged)) = rest.split_once('<') {
        let Some((_, after)) = tagged.split_once('>') else {
            break;
        };
        clean.push_str(before);
        rest = after;
    }
    clean.push_str(rest);
    clean
}

struct Spoken {
    text: String,
    speaker: Option<String>,
    offset_ms: Option<f64>,
    metadata: Data,
}

fn caption(block: &str) -> Option<Spoken> {
    let lines: Vec<&str> = block.split('\n').collect();
    let at = lines.iter().position(|line| is_timed(line))?;
    let times = groups::<3>(&TIMES, lines.get(at)?);
    let clock = |index: usize| times?.get(index).copied().flatten().map(milliseconds);
    let body = lines.get(at + 1..).unwrap_or_default().join("\n");
    let voice = voice(&body);
    let clean = untagged(&body);
    let clean = trimmed(&clean);
    let label = groups::<2>(&CAPTION_SPEAKER, clean).and_then(|found| found[1]);
    let content = match (voice, label) {
        (None, Some(label)) => trimmed(clean.get(label.len() + 1..).unwrap_or_default()),
        _ => clean,
    };
    let mut metadata = Data::default();
    if let Some(end) = clock(2) {
        metadata.put("end_offset_ms".into(), JsValue::Number(end));
    }
    metadata.set("format", "captions");
    (!content.is_empty()).then(|| Spoken {
        text: content.to_owned(),
        speaker: voice.or(label).map(str::to_owned),
        offset_ms: clock(1),
        metadata,
    })
}

fn spoken_lines(text: &str) -> Vec<Spoken> {
    let mut result: Vec<Spoken> = Vec::new();
    for line in text.split('\n').filter(|line| !trimmed(line).is_empty()) {
        let mut metadata = Data::default();
        if let Some([_, clock, Some(speaker), Some(said)]) = groups::<4>(&SPEAKER_LINE, line) {
            // The label may be a time of day or an elapsed time: it is kept without guessing.
            metadata.put("timestamp_label".into(), clock.map_or(JsValue::Null, js));
            metadata.set("format", "speaker-lines");
            result.push(Spoken {
                text: said.to_owned(),
                speaker: Some(trimmed(speaker).to_owned()),
                offset_ms: None,
                metadata,
            });
        } else if let Some(last) = result.last_mut() {
            last.text.push('\n');
            last.text.push_str(line);
        } else {
            metadata.set("format", "plain");
            result.push(Spoken {
                text: line.to_owned(),
                speaker: None,
                offset_ms: None,
                metadata,
            });
        }
    }
    result
}

/// Reads VTT, SRT and the speaker lines of Google Docs; what does not say who or when stays
/// without it.
pub fn parse_transcript(text: &str) -> Vec<Part> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = trimmed(&text);
    let blocks = split(&BLANK_LINE, text);
    let part = |spoken: &Spoken, text: JsString| Part {
        text,
        speaker: spoken.speaker.clone(),
        offset_ms: spoken.offset_ms,
        metadata: spoken.metadata.clone(),
        ..Part::default()
    };
    if blocks.iter().any(|block| block.contains("-->")) {
        let captions = blocks.iter().filter_map(|block| caption(block));
        return captions
            .map(|one| part(&one, one.text.as_str().into()))
            .collect();
    }
    let mut parts = Vec::new();
    for spoken in spoken_lines(text) {
        if hub_js::utf16_len(&spoken.text) <= 20_000 {
            parts.push(part(&spoken, spoken.text.as_str().into()));
        } else {
            let pieces = split_text(&spoken.text, 4000);
            parts.extend(pieces.into_iter().map(|piece| part(&spoken, piece.text)));
        }
    }
    parts
}
