//! A JSON document that is edited and written back without the losses of `JSON.parse`: repeated
//! keys stay where they are and integers beyond the range of a double keep their digits.

use hub_js::{JsString, JsValue};

/// Largest integer a JavaScript number holds exactly.
const SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[derive(Clone, Debug, PartialEq)]
pub enum Document {
    /// `null`, `true`, `false`, a string or a number, already in its written form.
    Scalar(String),
    Array(Vec<Document>),
    Object(Vec<(JsString, Document)>),
}

impl Document {
    pub fn empty() -> Self {
        Self::Object(Vec::new())
    }

    /// `None` when `JSON.parse` rejects the text.
    pub fn parse(text: &str) -> Result<Self, hub_js::Error> {
        hub_js::parse(text)?;
        let mut reader = Reader { text, at: 0 };
        Ok(reader.value())
    }

    pub fn from_value(value: &JsValue) -> Self {
        match value {
            JsValue::Array(items) => Self::Array(items.iter().map(Self::from_value).collect()),
            JsValue::Object(entries) => Self::Object(
                entries
                    .iter()
                    .map(|(key, item)| (key.clone(), Self::from_value(item)))
                    .collect(),
            ),
            scalar => Self::Scalar(hub_js::stringify(scalar)),
        }
    }

    pub fn as_object_mut(&mut self) -> Option<&mut Vec<(JsString, Document)>> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    /// The effective value of a key: the last one, as `JSON.parse` takes it.
    pub fn get(&self, key: &str) -> Option<&Document> {
        let Self::Object(entries) = self else {
            return None;
        };
        let name = JsString::from(key);
        entries
            .iter()
            .rev()
            .find(|(existing, _)| *existing == name)
            .map(|(_, value)| value)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Document> {
        let name = JsString::from(key);
        self.as_object_mut()?
            .iter_mut()
            .rev()
            .find(|(existing, _)| *existing == name)
            .map(|(_, value)| value)
    }

    /// Assigns the effective entry of a key, or appends one. Nothing is done on a non-object.
    pub fn set(&mut self, key: &str, value: Document) {
        if let Some(found) = self.get_mut(key) {
            *found = value;
        } else if let Some(entries) = self.as_object_mut() {
            entries.push((key.into(), value));
        }
    }

    /// Removes every entry of the key, so that no earlier one takes its place.
    pub fn remove(&mut self, key: &str) {
        let name = JsString::from(key);
        if let Some(entries) = self.as_object_mut() {
            entries.retain(|(existing, _)| *existing != name);
        }
    }

    /// The text of a string scalar.
    pub fn as_string(&self) -> Option<JsString> {
        let Self::Scalar(raw) = self else {
            return None;
        };
        match hub_js::parse(raw) {
            Ok(JsValue::String(text)) => Some(text),
            _ => None,
        }
    }

    /// `JSON.stringify(value, null, 2)`, followed by a newline.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        write(self, 0, &mut out);
        out.push('\n');
        out
    }
}

/// Reads text that `hub_js::parse` already accepted.
struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl Reader<'_> {
    fn rest(&self) -> &[u8] {
        self.text.as_bytes().get(self.at..).unwrap_or_default()
    }

    fn peek(&mut self) -> Option<u8> {
        while matches!(self.rest().first(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
        self.rest().first().copied()
    }

    /// The source of the string that starts here, quotes included.
    fn string_token(&mut self) -> &str {
        let start = self.at;
        let mut escaped = false;
        let length = self.rest().iter().skip(1).position(|byte| {
            let closes = *byte == b'"' && !escaped;
            escaped = *byte == b'\\' && !escaped;
            closes
        });
        self.at += length.map_or(self.rest().len(), |found| found + 2);
        self.text.get(start..self.at).unwrap_or_default()
    }

    fn string(&mut self) -> JsString {
        match hub_js::parse(self.string_token()) {
            Ok(JsValue::String(text)) => text,
            _ => JsString::default(),
        }
    }

    fn value(&mut self) -> Document {
        match self.peek() {
            Some(open @ (b'{' | b'[')) => {
                self.at += 1;
                let mut entries = Vec::new();
                let mut items = Vec::new();
                loop {
                    match self.peek() {
                        Some(b'}' | b']') | None => {
                            self.at += 1;
                            break;
                        }
                        Some(b',') => self.at += 1,
                        _ if open == b'{' => {
                            let key = self.string();
                            self.peek();
                            self.at += 1;
                            entries.push((key, self.value()));
                        }
                        _ => items.push(self.value()),
                    }
                }
                if open == b'{' {
                    Document::Object(entries)
                } else {
                    Document::Array(items)
                }
            }
            Some(b'"') => {
                let text = self.string();
                Document::Scalar(hub_js::stringify(&JsValue::String(text)))
            }
            _ => {
                let start = self.at;
                while self
                    .rest()
                    .first()
                    .is_some_and(|byte| !b",}] \t\r\n".contains(byte))
                {
                    self.at += 1;
                }
                let raw = self.text.get(start..self.at).unwrap_or_default();
                Document::Scalar(number_or_literal(raw))
            }
        }
    }
}

/// The written form of a number or literal token: as JavaScript writes it, except for integers
/// that a double cannot hold.
fn number_or_literal(raw: &str) -> String {
    match hub_js::parse(raw) {
        Ok(JsValue::Number(found)) => {
            let integer = !raw.contains(['.', 'e', 'E']);
            if integer && found.abs() > SAFE_INTEGER {
                raw.to_owned()
            } else {
                hub_js::stringify(&JsValue::Number(found))
            }
        }
        _ => raw.to_owned(),
    }
}

/// Sort key of the property order of ordinary objects: array indexes first.
fn property_rank(key: &JsString) -> (u8, u32) {
    let text = key.to_string_lossy();
    match text.parse::<u32>() {
        Ok(index) if index != u32::MAX && index.to_string() == text => (0, index),
        _ => (1, 0),
    }
}

fn write(document: &Document, depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth + 1);
    let close = |out: &mut String, empty: bool, mark: char| {
        if !empty {
            out.push('\n');
            out.push_str(&"  ".repeat(depth));
        }
        out.push(mark);
    };
    let separator = |out: &mut String, index: usize| {
        out.push_str(if index == 0 { "\n" } else { ",\n" });
        out.push_str(&indent);
    };
    match document {
        Document::Scalar(raw) => out.push_str(raw),
        Document::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                separator(out, index);
                write(item, depth + 1, out);
            }
            close(out, items.is_empty(), ']');
        }
        Document::Object(entries) => {
            out.push('{');
            let mut ordered: Vec<_> = entries.iter().collect();
            ordered.sort_by_key(|(key, _)| property_rank(key));
            for (index, (key, item)) in ordered.into_iter().enumerate() {
                separator(out, index);
                out.push_str(&hub_js::stringify(&JsValue::String(key.clone())));
                out.push_str(": ");
                write(item, depth + 1, out);
            }
            close(out, entries.is_empty(), '}');
        }
    }
}
