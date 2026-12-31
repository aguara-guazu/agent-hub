//! What a worker says and does, for the person that looks at it. Never part of its status, of the
//! database or of what the tools of the agents answer.

use std::collections::{HashSet, VecDeque};
use std::sync::LazyLock;

use hub_js::{JsValue, stringify};
use regress::Regex;
use serde::Serialize;
use uuid::Uuid;

use crate::moment;

const MOST_ITEMS: usize = 500;
const MOST_BYTES: usize = 262_144;
const LONGEST_ITEM: usize = 32_768;
const PIECE: usize = 512;
const BATCH: usize = 2048;
const MOST_SECRETS: usize = 128;
const MOST_SECRET_BYTES: usize = 16_384;
const LONGEST_KEY: usize = 1024;
/// The longest name of a key, with its quotes and spaces.
const NAME: usize = 64;
/// Fewer letters than these of a known secret tell nothing about it.
const HINT: usize = 4;

/// A mark before the quotes is of a JSON inside another.
static SECRETS: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let pattern = r#"(?:invitation|session_key|AGENTHUB_CHAT_SESSION_KEY)(?:\\*["'])?\s*[:=]\s*(?:\\*["'])?([A-Za-z0-9_./+\-=]{16,500})"#;
    Regex::with_flags(pattern, "i").ok()
});

/// A key at the end of a text, which may not be the whole of it.
static BEGUN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let pattern = r#"(?:invitation|session_key|AGENTHUB_CHAT_SESSION_KEY)(?:\\*["'])?\s*[:=]\s*(?:\\*["'])?([A-Za-z0-9_./+\-=]{1,500})$"#;
    Regex::with_flags(pattern, "i").ok()
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    pub seq: u64,
    pub at: String,
    pub kind: Kind,
    pub text: String,
}

/// What there is after a cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Activity {
    pub generation: String,
    pub items: Vec<Item>,
    pub next_cursor: u64,
    pub truncated: bool,
}

struct Batch {
    key: String,
    kind: Kind,
    text: String,
}

struct Stream {
    key: String,
    kind: Kind,
    /// In UTF-16 units, as the final text is measured.
    length: usize,
    ended: bool,
    /// The end of what came, while it can be the beginning of a secret.
    tail: String,
    /// What came just before: the name of a key that comes in the next piece.
    before: String,
}

pub(crate) struct Record {
    generation: String,
    items: VecDeque<(Item, usize)>,
    seq: u64,
    bytes: usize,
    secrets: HashSet<String>,
    secret_bytes: usize,
    /// With more secrets than those kept, nothing else is shown.
    full: bool,
    tail_bytes: usize,
    batch: Option<Batch>,
    streams: VecDeque<Stream>,
    /// When the last output of the agent or of its tools came.
    pub worked_at: Option<i64>,
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The byte where the text has that many UTF-16 units; never inside a character.
fn at_unit(text: &str, unit: usize) -> usize {
    let mut seen = 0;
    for (at, character) in text.char_indices() {
        if seen + character.len_utf16() > unit {
            return at;
        }
        seen += character.len_utf16();
    }
    text.len()
}

/// How much of the end of a text is a key that may go on.
fn begun(text: &str) -> usize {
    let found = BEGUN.as_ref().and_then(|pattern| pattern.find(text));
    let key = found.and_then(|found| found.group(1));
    key.map_or(0, |key| key.len())
}

/// The end of a text, without breaking a character.
fn last(text: &str, bytes: usize) -> &str {
    let from = text.len().saturating_sub(bytes);
    let from = (from..text.len()).find(|at| text.is_char_boundary(*at));
    from.map_or("", |from| split(text, from).1)
}

fn split(text: &str, at: usize) -> (&str, &str) {
    text.split_at_checked(at).unwrap_or((text, ""))
}

impl Record {
    pub fn new(prompt: &str) -> Self {
        let mut record = Self {
            generation: Uuid::new_v4().to_string(),
            items: VecDeque::new(),
            seq: 0,
            bytes: 0,
            secrets: HashSet::new(),
            secret_bytes: 0,
            full: false,
            tail_bytes: 0,
            batch: None,
            streams: VecDeque::new(),
            worked_at: None,
        };
        record.learn(prompt);
        record
    }

    fn learn(&mut self, text: &str) {
        let Some(pattern) = SECRETS.as_ref() else {
            self.full = true;
            return;
        };
        for found in pattern.find_iter(text) {
            if let Some(secret) = found.group(1).and_then(|range| text.get(range)) {
                self.hide(secret);
            }
        }
    }

    pub fn hide(&mut self, secret: &str) {
        if secret.is_empty() || self.secrets.contains(secret) {
            return;
        }
        let bytes = self.secret_bytes + secret.len();
        if self.secrets.len() >= MOST_SECRETS || bytes > MOST_SECRET_BYTES {
            self.full = true;
            return;
        }
        self.secret_bytes = bytes;
        self.secrets.insert(secret.to_owned());
    }

    fn redacted(&mut self, text: &str) -> Option<String> {
        self.learn(text);
        if self.full {
            return None;
        }
        let mut text = text.to_owned();
        // The longest first: one can be inside another.
        let mut secrets: Vec<&String> = self.secrets.iter().collect();
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        for secret in secrets {
            if text.contains(secret.as_str()) {
                text = text.replace(secret.as_str(), "[redacted]");
            }
        }
        Some(text)
    }

    fn flush(&mut self) {
        if let Some(batch) = self.batch.take() {
            self.emit(batch.kind, &batch.text);
        }
    }

    fn works(&mut self, kind: Kind) {
        if kind != Kind::User {
            self.worked_at = Some(moment::now_ms());
        }
    }

    pub fn add(&mut self, kind: Kind, text: &str) {
        self.flush();
        if !text.is_empty() {
            self.works(kind);
            self.emit(kind, text);
        }
    }

    fn emit(&mut self, kind: Kind, text: &str) {
        let Some(mut text) = self.redacted(text).filter(|text| !text.is_empty()) else {
            return;
        };
        if let Some(start) = text.as_bytes().get(..LONGEST_ITEM)
            && text.len() > LONGEST_ITEM
        {
            text = format!("{}\n[truncated]", String::from_utf8_lossy(start));
        }
        self.seq += 1;
        let item = Item {
            seq: self.seq,
            at: moment::now(),
            kind,
            text,
        };
        let size = serde_json::to_string(&item).map_or(0, |item| item.len());
        self.bytes += size;
        self.items.push_back((item, size));
        while self.items.len() > MOST_ITEMS || self.bytes > MOST_BYTES {
            let Some((_, size)) = self.items.pop_front() else {
                break;
            };
            self.bytes -= size;
        }
    }

    /// How much of the end of a text can be the beginning of a known secret.
    fn unsure(&self, text: &str) -> usize {
        let mut keep = 0;
        for secret in &self.secrets {
            let longest = secret.len().saturating_sub(1).min(text.len());
            let ends = |length: &usize| {
                secret
                    .as_bytes()
                    .get(..*length)
                    .is_some_and(|start| text.as_bytes().ends_with(start))
            };
            if let Some(length) = (keep + 1..=longest).rev().find(ends) {
                keep = length;
            }
        }
        keep
    }

    /// A piece of a text that comes in pieces, or the whole of it when it `ended`: then only what
    /// had not come is new.
    pub fn stream(&mut self, key: &str, kind: Kind, value: &str, ended: bool) {
        if value.is_empty() {
            return;
        }
        let key = split(key, at_unit(key, LONGEST_KEY)).0;
        let known = self.streams.iter().position(|stream| stream.key == key);
        let previous = known.and_then(|at| self.streams.get_mut(at));
        if previous.as_ref().is_some_and(|previous| previous.ended) {
            return;
        }
        let (length, tail, before) = previous.map_or_else(Default::default, |previous| {
            let (tail, before) = (&mut previous.tail, &mut previous.before);
            (
                previous.length,
                std::mem::take(tail),
                std::mem::take(before),
            )
        });
        self.tail_bytes -= tail.len();
        let new = match ended {
            true => split(value, at_unit(value, length)).1,
            false => value,
        };
        if !new.is_empty() {
            self.works(kind);
        }
        let mut safe = tail + new;
        let mut seen = before + &safe;
        let mut kept = String::new();
        if !ended {
            let keep = self.unsure(&safe).max(begun(&seen)).min(safe.len());
            if keep > 0 {
                let (start, end) = split(&safe, safe.len() - keep);
                kept = end.to_owned();
                safe = start.to_owned();
                self.tail_bytes += kept.len();
                if self.tail_bytes > MOST_SECRET_BYTES {
                    self.tail_bytes -= kept.len();
                    self.full = true;
                    kept.clear();
                }
            }
        }
        seen.truncate(seen.len() - kept.len());
        self.learn(&seen);
        self.show(key, kind, &safe);
        if ended {
            self.flush();
        }
        let length = match ended {
            true => units(value),
            false => length + units(value),
        };
        let stream = Stream {
            key: key.to_owned(),
            kind,
            length,
            ended,
            tail: kept,
            before: last(&seen, NAME).to_owned(),
        };
        match known.and_then(|at| self.streams.get_mut(at)) {
            Some(slot) => *slot = stream,
            None => self.streams.push_back(stream),
        }
        while self.streams.len() > MOST_ITEMS {
            let Some(oldest) = self.streams.pop_front() else {
                break;
            };
            self.tail_bytes -= oldest.tail.len();
        }
    }

    fn show(&mut self, key: &str, kind: Kind, text: &str) {
        // Another stream closes the batch, so what is interleaved stays in order.
        let other = |batch: &Batch| batch.key != key || batch.kind != kind;
        if self.batch.as_ref().is_some_and(other) {
            self.flush();
        }
        let text = self.redacted(text).unwrap_or_default();
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let (piece, after) = split(rest, at_unit(rest, PIECE));
            rest = after;
            let full = |batch: &Batch| batch.text.len() + piece.len() > BATCH;
            if self.batch.as_ref().is_some_and(full) {
                self.flush();
            }
            let batch = self.batch.get_or_insert_with(|| Batch {
                key: key.to_owned(),
                kind,
                text: String::new(),
            });
            batch.text.push_str(piece);
            if batch.text.len() >= BATCH {
                self.flush();
            }
        }
    }

    /// Shows what was kept of the texts that nobody will go on with: they did not `end`.
    pub fn settle(&mut self) {
        let mut streams = std::mem::take(&mut self.streams);
        for stream in streams.iter_mut().filter(|stream| !stream.tail.is_empty()) {
            let tail = std::mem::take(&mut stream.tail);
            self.tail_bytes -= tail.len();
            let seen = format!("{}{tail}", stream.before);
            self.learn(&seen);
            let unsure = self.unsure(&tail);
            if unsure < HINT || self.secrets.contains(&tail) {
                self.show(&stream.key, stream.kind, &tail);
            } else {
                let sure = split(&tail, tail.len() - unsure).0;
                self.show(&stream.key, stream.kind, &format!("{sure}[redacted]"));
            }
            stream.before = last(&seen, NAME).to_owned();
        }
        self.streams = streams;
    }

    pub fn read(&mut self, after: u64) -> Activity {
        self.flush();
        let first = self.items.front().map_or(1, |(item, _)| item.seq);
        let later = self.items.iter().filter(|(item, _)| item.seq > after);
        Activity {
            generation: self.generation.clone(),
            items: later.map(|(item, _)| item.clone()).collect(),
            next_cursor: self.seq,
            truncated: first > after.saturating_add(1),
        }
    }
}

/// The call of a tool in one line: its name and what it was given.
pub(crate) fn call(name: &str, input: Option<&serde_json::Value>) -> String {
    let input = input.filter(|input| !input.is_null());
    let input = input.map_or_else(|| "{}".to_owned(), |input| stringify(&JsValue::from(input)));
    format!("{name} {input}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    const KEY: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef0123456789";

    fn shown(record: &mut Record) -> String {
        let items = record.read(0).items.into_iter();
        items.map(|item| item.text).collect()
    }

    #[test]
    fn a_new_key_is_hidden_wherever_its_text_is_cut() {
        let texts = [
            format!("Use session_key={KEY} from now on"),
            format!("Use session_key = {KEY}"),
            format!(r#"{{"text":"{{\"session_key\":\"{KEY}\",\"x\":1}}"}}"#),
            format!(r#"\\\"AGENTHUB_CHAT_SESSION_KEY\\\": \\\"{KEY}\\\""#),
            format!("ñ invitation: '{KEY}' ñ"),
        ];
        for text in &texts {
            let whole = text.replace(KEY, "[redacted]");
            let mut record = Record::new("");
            record.add(Kind::Assistant, text);
            assert_eq!(shown(&mut record), whole);
            let cuts: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
            for first in &cuts {
                for second in cuts.iter().filter(|second| *second >= first) {
                    let mut record = Record::new("");
                    let pieces = [
                        text.get(..*first),
                        text.get(*first..*second),
                        text.get(*second..),
                    ];
                    let mut before = String::new();
                    for piece in pieces {
                        record.stream("one", Kind::Assistant, piece.unwrap(), false);
                        before = shown(&mut record);
                        let part = KEY.get(..4).unwrap();
                        assert!(!before.contains(part), "{first} {second}: {before}");
                    }
                    record.stream("one", Kind::Assistant, text, true);
                    let after = shown(&mut record);
                    assert_eq!(after, whole, "{first} {second}: {before}");
                }
            }
        }
    }

    #[test]
    fn what_was_kept_is_shown_when_nothing_else_comes() {
        let told = |pieces: &[&str]| {
            let mut record = Record::new(&format!("session_key={KEY}"));
            for piece in pieces {
                record.stream("one", Kind::Assistant, piece, false);
            }
            record.settle();
            let settled = shown(&mut record);
            record.settle();
            assert_eq!(shown(&mut record), settled);
            settled
        };
        let new = "zyxwvutsrqponmlkjihgfedcba987";
        for (pieces, whole) in [
            (["The invitation: ", "accepted"], "The invitation: accepted"),
            (["The invitation: acc", "ABC"], "The invitation: accABC"),
            (["The invitation: ", new], "The invitation: [redacted]"),
            (["The invitation: ", KEY], "The invitation: [redacted]"),
            (["It is ", "x ABCDEFG"], "It is x [redacted]"),
            (["It is ", KEY], "It is [redacted]"),
        ] {
            assert_eq!(told(&pieces), whole);
        }
    }

    #[test]
    fn what_is_not_a_key_comes_as_it_is_said() {
        let mut record = Record::new("");
        for piece in ["the pages", " of its session", "_key are", " again"] {
            record.stream("one", Kind::Assistant, piece, false);
        }
        assert_eq!(shown(&mut record), "the pages of its session_key are again");
    }
}
