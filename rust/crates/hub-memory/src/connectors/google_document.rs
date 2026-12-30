//! The fragments and the speakers of a Google document. Transcript tabs are told apart from the
//! summaries, and every fragment keeps the coordinates of its paragraph.

use std::sync::LazyLock;

use hub_js::JsValue;
use icu_normalizer::ComposingNormalizerBorrowed;
use regress::Regex;
use sha2::{Digest, Sha256};

use crate::connectors::values::{filled, given, items, or_null, shown};
use crate::data::{Data, js, object, string, to_text, truthy};
use hub_contracts::memory::{is_space, trimmed};

fn pattern(source: &str, flags: &str) -> Option<Regex> {
    Regex::with_flags(source, flags).ok()
}

static TRANSCRIPT: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern("transcrip(?:t|ci[oó]n)", "i"));
static ENDED: LazyLock<Option<Regex>> = LazyLock::new(|| pattern("finaliz|ended|termin", "i"));
static NOTES: LazyLock<Option<Regex>> = LazyLock::new(|| {
    pattern(
        r"^(resumen|summary|notas|notes|decisiones|decisions|detalles|details|pr[oó]ximos pasos)$",
        "i",
    )
});
static CLOCK: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"^(\d{1,3}):([0-5]\d):([0-5]\d)$", ""));
static LABEL: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"^([\p{L}\p{M}\p{N} ._'’()@+-]{1,120}):\s*(.*)$", "u"));
static SCHEME: LazyLock<Option<Regex>> = LazyLock::new(|| pattern("^https?$", "i"));

fn found(regex: &Option<Regex>, text: &str) -> bool {
    regex
        .as_ref()
        .is_some_and(|regex| regex.find(text).is_some())
}

/// The captures of `regex` over `text`.
fn captures<'a>(regex: &Option<Regex>, text: &'a str) -> Option<Vec<&'a str>> {
    let matched = regex.as_ref()?.find(text)?;
    let group = |range: Option<std::ops::Range<usize>>| {
        range.and_then(|range| text.get(range)).unwrap_or_default()
    };
    Some(matched.captures.iter().cloned().map(group).collect())
}

fn normalized(name: &str) -> String {
    let composed = ComposingNormalizerBorrowed::new_nfkc().normalize(name);
    let words: Vec<&str> = composed
        .split(is_space)
        .filter(|word| !word.is_empty())
        .collect();
    hub_js::lower(&words.join(" ")).into_owned()
}

/// Two entries of the roster that are one person.
fn same_person(kept: &JsValue, other: &JsValue) -> bool {
    match filled(kept.get("person_id")) {
        Some(id) => other.get("person_id") == Some(id),
        None => kept.get("external_id") == other.get("external_id"),
    }
}

#[derive(Default)]
pub(super) struct Parsed {
    pub fragments: Vec<JsValue>,
    /// The speakers, in the order they first spoke.
    pub participants: Vec<JsValue>,
    pub speaker_lines: u32,
}

struct Parser {
    document: String,
    roster: Vec<(String, Vec<JsValue>)>,
    speakers: Vec<String>,
    parsed: Parsed,
}

/// The tab being read.
struct Tab<'a> {
    id: &'a str,
    title: &'a str,
}

fn line_id(tab: &str, text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{tab}:{hex}")
}

fn paragraph_text(paragraph: Option<&JsValue>) -> String {
    let elements = items(paragraph.and_then(|paragraph| paragraph.get("elements")));
    let text: String = elements
        .iter()
        .map(|element| {
            let run = element.get("textRun").and_then(|run| run.get("content"));
            let person = element
                .get("person")
                .and_then(|person| person.get("personProperties"))
                .and_then(|person| person.get("name"));
            given(run)
                .or_else(|| given(person))
                .map(to_text)
                .unwrap_or_default()
        })
        .collect();
    trimmed(&text).to_owned()
}

impl Parser {
    /// Who the label `name` is: a single entry of the roster, or a speaker of this document only.
    fn speaker(&mut self, name: &str) -> (JsValue, usize) {
        let key = normalized(name);
        let matches = self.roster.iter().find(|(known, _)| *known == key);
        let matches = matches.map_or(&[] as &[JsValue], |(_, matches)| matches);
        let count = matches.len();
        let person = match matches {
            [only] => only.clone(),
            _ => object([
                (
                    "external_id",
                    js(format!("docs:{}:speaker:{key}", self.document)),
                ),
                ("name", js(name)),
                ("identity_verified", js(false)),
                (
                    "email_status",
                    js(if count > 1 { "ambiguous" } else { "missing" }),
                ),
            ]),
        };
        let id = shown(person.get("external_id"));
        match self.speakers.iter().position(|known| *known == id) {
            Some(place) => {
                if let Some(speaker) = self.parsed.participants.get_mut(place) {
                    *speaker = person.clone();
                }
            }
            None => {
                self.speakers.push(id);
                self.parsed.participants.push(person.clone());
            }
        }
        (person, count)
    }

    fn visit(&mut self, elements: &[JsValue], tab: &Tab<'_>, inherited: bool) {
        let mut in_transcript = inherited || found(&TRANSCRIPT, tab.title);
        let mut offset: Option<i64> = None;
        for element in elements {
            let paragraph = element.get("paragraph");
            let text = paragraph_text(paragraph);
            let style = paragraph
                .and_then(|paragraph| paragraph.get("paragraphStyle"))
                .and_then(|style| style.get("namedStyleType"));
            let heading = string(style).is_some_and(|style| style.starts_with("HEADING"));
            if heading && found(&TRANSCRIPT, &text) && !found(&ENDED, &text) {
                in_transcript = true;
            }
            if in_transcript && let Some(time) = captures(&CLOCK, &text) {
                let part = |at: usize| {
                    let digits = time.get(at).copied().unwrap_or_default();
                    digits.parse::<i64>().unwrap_or_default()
                };
                offset = Some((part(0) * 3600 + part(1) * 60 + part(2)) * 1000);
            }
            if heading && found(&NOTES, &text) {
                in_transcript = false;
                offset = None;
            }
            if !text.is_empty() {
                let spoken = in_transcript && !heading;
                // Some exports put several speaker lines in one paragraph.
                let lines: Vec<&str> = match spoken {
                    true => text
                        .split('\n')
                        .map(|line| line.strip_suffix('\r').unwrap_or(line))
                        .filter(|line| !trimmed(line).is_empty())
                        .collect(),
                    false => vec![text.as_str()],
                };
                for line in lines {
                    self.line(element, tab, line, spoken, in_transcript, offset);
                }
            }
            let table = element.get("table");
            for row in items(table.and_then(|table| table.get("tableRows"))) {
                for cell in items(row.get("tableCells")) {
                    self.visit(&items(cell.get("content")), tab, in_transcript);
                }
            }
        }
    }

    fn line(
        &mut self,
        element: &JsValue,
        tab: &Tab<'_>,
        line: &str,
        spoken: bool,
        in_transcript: bool,
        offset: Option<i64>,
    ) {
        let mut metadata = Data::default();
        metadata.set("tab", tab.id);
        metadata.set("tab_title", tab.title);
        metadata.put("start_index".into(), or_null(element.get("startIndex")));
        metadata.put("end_index".into(), or_null(element.get("endIndex")));
        let labelled = spoken
            .then(|| captures(&LABEL, trimmed(line)))
            .flatten()
            .filter(|label| !label.first().is_some_and(|name| found(&SCHEME, name)));
        let mut fragment = Data::default();
        if let Some(label) = labelled {
            let name = trimmed(label.first().copied().unwrap_or_default()).to_owned();
            let said = trimmed(label.get(1).copied().unwrap_or_default());
            let said = if said.is_empty() { trimmed(line) } else { said };
            let (person, matches) = self.speaker(&name);
            fragment.set("text", said);
            if let Some(id) = person.get("external_id") {
                fragment.put("speaker".into(), id.clone());
            }
            fragment.set("external_id", line_id(tab.id, line));
            if let Some(offset) = offset {
                fragment.set("offset_ms", offset);
            }
            metadata.set("original_text", line);
            metadata.set("format", "google-docs-transcript");
            metadata.set("speaker_display_name", name.as_str());
            let resolution = match matches {
                1 => "meeting_roster",
                0 => "label_only",
                _ => "ambiguous",
            };
            metadata.set("speaker_resolution", resolution);
            if offset.is_some() {
                metadata.set("timestamp_precision", "section");
            }
            self.parsed.speaker_lines += 1;
        } else {
            fragment.set("text", line);
            fragment.set("external_id", line_id(tab.id, line));
            let format = match in_transcript {
                true => "google-docs-transcript-context",
                false => "google-docs-document",
            };
            metadata.set("format", format);
        }
        fragment.put("metadata".into(), metadata.into_value());
        self.parsed.fragments.push(fragment.into_value());
    }

    fn tabs(&mut self, tabs: &[JsValue]) {
        for tab in tabs {
            let property = |name: &str| {
                let properties = tab.get("tabProperties");
                let value = properties.and_then(|properties| properties.get(name));
                given(value).map(to_text).unwrap_or_default()
            };
            let (id, title) = (property("tabId"), property("title"));
            let body = tab.get("documentTab").and_then(|tab| tab.get("body"));
            let content = items(body.and_then(|body| body.get("content")));
            let tab_read = Tab {
                id: &id,
                title: &title,
            };
            self.visit(&content, &tab_read, false);
            self.tabs(&items(tab.get("childTabs")));
        }
    }
}

/// `roster` holds the participants of the meetings the document belongs to.
pub(super) fn parse(document: &JsValue, id: &str, roster: &[JsValue]) -> Parsed {
    let mut known: Vec<(String, Vec<JsValue>)> = Vec::new();
    for person in roster {
        let name = normalized(&shown(person.get("name")));
        match known.iter_mut().find(|(other, _)| *other == name) {
            Some((_, matches)) => {
                if !matches.iter().any(|kept| same_person(kept, person)) {
                    matches.push(person.clone());
                }
            }
            None => known.push((name, vec![person.clone()])),
        }
    }
    let mut parser = Parser {
        document: id.to_owned(),
        roster: known,
        speakers: Vec::new(),
        parsed: Parsed::default(),
    };
    let tabs = items(document.get("tabs"));
    if truthy(document.get("tabs")) && !tabs.is_empty() {
        parser.tabs(&tabs);
    } else {
        let title = given(document.get("title"))
            .map(to_text)
            .unwrap_or_default();
        let body = document.get("body");
        let content = items(body.and_then(|body| body.get("content")));
        let tab = Tab {
            id: "",
            title: &title,
        };
        parser.visit(&content, &tab, false);
    }
    parser.parsed
}
