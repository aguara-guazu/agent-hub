//! What the session readers share (`usage-consumption/files.ts`).

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use hub_contracts::usage::ConsumptionEvent;
use hub_js::{JsValue, iso_string, parse_date};
use serde_json::{Map, Value};

use crate::js::field;

/// A session linked to an agent, with the cursor of its last reading.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub hub_session_id: String,
    pub native_session_id: String,
    pub cli_kind: String,
    pub source: String,
    pub file_path: Option<String>,
    pub file_offset: u64,
    pub scan_state: JsValue,
}

impl Link {
    pub fn from_value(value: &JsValue) -> Self {
        Self {
            hub_session_id: field(value, "hub_session_id"),
            native_session_id: field(value, "native_session_id"),
            cli_kind: field(value, "cli_kind"),
            source: field(value, "source"),
            file_path: string(value.get("file_path")),
            file_offset: num(value.get("file_offset")) as u64,
            scan_state: value.get("scan_state").cloned().unwrap_or(JsValue::Null),
        }
    }
}

/// Events read from one session file and the cursor to store after they are sent.
#[derive(Clone, Debug)]
pub struct ReadResult {
    pub events: Vec<ConsumptionEvent>,
    pub file_path: String,
    pub file_offset: u64,
    pub scan_state: JsValue,
}

/// Non negative finite numbers; anything else counts as zero.
pub fn num(value: Option<&JsValue>) -> f64 {
    match value {
        Some(JsValue::Number(found)) if found.is_finite() && *found > 0.0 => *found,
        _ => 0.0,
    }
}

pub(crate) fn string(value: Option<&JsValue>) -> Option<String> {
    value
        .and_then(JsValue::as_str_units)
        .map(|found| found.to_string_lossy())
}

pub(crate) fn blocks(content: Option<&JsValue>) -> &[JsValue] {
    match content {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

/// `String.length`.
pub(crate) fn units(value: Option<&JsValue>) -> Option<f64> {
    value
        .and_then(JsValue::as_str_units)
        .map(|found| found.units().len() as f64)
}

/// The length of the text of a string or of a list of text blocks. The text is never kept.
pub(crate) fn text_length(content: Option<&JsValue>) -> f64 {
    units(content).unwrap_or_else(|| {
        blocks(content)
            .iter()
            .filter_map(|block| units(block.get("text")))
            .sum()
    })
}

/// The record time in ISO form; the present one when it has none.
pub(crate) fn occurred_at(row: &JsValue) -> String {
    string(row.get("timestamp"))
        .and_then(|stamp| parse_date(&stamp))
        .and_then(iso_string)
        .unwrap_or_else(hub_contracts::core::now_iso)
}

pub(crate) fn parse_line(line: &str) -> Option<JsValue> {
    hub_js::parse(line)
        .ok()
        .filter(|row| matches!(row, JsValue::Object(_)))
}

pub(crate) fn amount(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9e15 {
        Value::from(value as i64)
    } else {
        Value::from(value)
    }
}

pub(crate) fn breakdown(parts: Vec<(String, f64)>) -> Map<String, Value> {
    parts
        .into_iter()
        .map(|(origin, value)| (origin, amount(value)))
        .collect()
}

/// Feeds the complete lines after `offset` to `consume`; `None` announces that the file is shorter
/// than the offset, so it was replaced and is read from the start. The returned offset is never
/// inside a line.
pub fn read_from(
    path: &Path,
    offset: u64,
    mut consume: impl FnMut(Option<&str>),
) -> io::Result<u64> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let start = if size < offset { 0 } else { offset };
    if start != offset {
        consume(None);
    }
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file.take(size - start));
    let mut complete = start;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        let Some(content) = line.strip_suffix(b"\n") else {
            return Ok(complete);
        };
        consume(Some(&String::from_utf8_lossy(content)));
        complete += read as u64;
    }
}
