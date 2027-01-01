//! A JSON document that is edited and written back without the losses of `JSON.parse`: repeated
//! keys stay where they are and integers beyond the range of a double keep their digits.

use std::ops::Range;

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

    /// The document written as `original`, a JSON text, is: what says the same keeps its bytes,
    /// and the members of a changed object or list keep their order and spacing.
    pub fn to_text_over(&self, original: &str) -> String {
        if hub_js::parse(original).is_err() {
            return self.to_text();
        }
        let mut reader = Reader {
            text: original,
            at: 0,
        };
        let root = reader.node();
        let indented = original.lines().find_map(|line| {
            let width = line.len() - line.trim_start_matches([' ', '\t']).len();
            line.get(..width).filter(|_| width > 0)
        });
        let style = Style {
            text: original,
            unit: indented.unwrap_or("  "),
            is_compact: !original.trim().contains('\n') && original.trim().len() > 2,
        };
        let mut out = original.get(..root.start).unwrap_or_default().to_owned();
        style.value(self, Some(&root), 0, &mut out);
        out.push_str(original.get(root.end..).unwrap_or_default());
        // The final line break is put or taken out by `keep_format`, as the file had it.
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out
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

    /// The value that starts here, with the place of each of its parts.
    fn node(&mut self) -> Node {
        let open = self.peek();
        let start = self.at;
        let mut members = Vec::new();
        if let Some(b'{' | b'[') = open {
            self.at += 1;
            let mut lead = self.at;
            loop {
                match self.peek() {
                    Some(b'}' | b']') | None => {
                        self.at += 1;
                        break;
                    }
                    Some(b',') => {
                        self.at += 1;
                        lead = self.at;
                    }
                    _ => {
                        let named = self.at;
                        let key = (open == Some(b'{')).then(|| {
                            let key = self.string();
                            self.peek();
                            self.at += 1;
                            key
                        });
                        let value = self.node();
                        let after = value.end;
                        self.peek();
                        members.push(Member {
                            key,
                            lead: lead..named,
                            name: named..value.start,
                            tail: after..self.at,
                            value,
                        });
                    }
                }
            }
        } else {
            self.value();
        }
        let end = self.at;
        let mut whole = Reader {
            text: self.text,
            at: start,
        };
        Node {
            start,
            end,
            value: whole.value(),
            members,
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

/// A value of a text, and where it is.
struct Node {
    start: usize,
    end: usize,
    value: Document,
    members: Vec<Member>,
}

/// An entry of an object or a list: the space before it, its name with the colon, and the space
/// after it.
struct Member {
    key: Option<JsString>,
    lead: Range<usize>,
    name: Range<usize>,
    tail: Range<usize>,
    value: Node,
}

/// How a text is written.
struct Style<'a> {
    text: &'a str,
    unit: &'a str,
    is_compact: bool,
}

impl<'a> Style<'a> {
    fn of(&self, range: &Range<usize>) -> &'a str {
        self.text.get(range.clone()).unwrap_or_default()
    }

    fn value(&self, document: &Document, old: Option<&Node>, depth: usize, out: &mut String) {
        if let Some(old) = old
            && old.value == *document
        {
            out.push_str(self.of(&(old.start..old.end)));
            return;
        }
        match (document, old) {
            (Document::Object(entries), Some(old)) if matches!(old.value, Document::Object(_)) => {
                let mut taken = vec![false; old.members.len()];
                let found = entries.iter().map(|(key, value)| {
                    let at = (0..old.members.len())
                        .find(|&at| !taken[at] && old.members[at].key.as_ref() == Some(key));
                    if let Some(at) = at {
                        taken[at] = true;
                    }
                    (Some(key), value, at)
                });
                let found: Vec<_> = found.collect();
                self.members(('{', '}'), &found, old, depth, out);
            }
            (Document::Array(items), Some(old)) if matches!(old.value, Document::Array(_)) => {
                // First the items that say the same, in their order; a changed one is then
                // written over the one that was at its place.
                let mut next = 0;
                let mut found: Vec<_> = items
                    .iter()
                    .map(|item| {
                        let rest = old.members.get(next..).unwrap_or_default();
                        let at = rest.iter().position(|member| member.value.value == *item);
                        let at = at.map(|at| at + next);
                        next = at.map_or(next, |at| at + 1);
                        (None, item, at)
                    })
                    .collect();
                let mut after = 0;
                for at in 0..found.len() {
                    if found[at].2.is_none() {
                        let until = found[at..].iter().find_map(|entry| entry.2);
                        let free = after < until.unwrap_or(old.members.len());
                        found[at].2 = free.then_some(after);
                    }
                    after = found[at].2.map_or(after, |old| old + 1);
                }
                self.members(('[', ']'), &found, old, depth, out);
            }
            _ if self.is_compact => compact(document, out),
            _ => indented(document, self.unit, depth, out),
        }
    }

    fn members(
        &self,
        (open, close): (char, char),
        entries: &[(Option<&JsString>, &Document, Option<usize>)],
        old: &Node,
        depth: usize,
        out: &mut String,
    ) {
        let usual = old.members.last();
        let margin = match self.is_compact {
            true => String::new(),
            false => format!("\n{}", self.unit.repeat(depth + 1)),
        };
        let closing = match usual {
            Some(member) => self.of(&member.tail).to_owned(),
            None if self.is_compact => String::new(),
            None => format!("\n{}", self.unit.repeat(depth)),
        };
        out.push(open);
        for (place, (key, value, at)) in entries.iter().enumerate() {
            let member = at.and_then(|at| old.members.get(at));
            if place > 0 {
                out.push(',');
            }
            match member.or(usual) {
                Some(member) => out.push_str(self.of(&member.lead)),
                None => out.push_str(&margin),
            }
            match (member, key) {
                (Some(member), _) => out.push_str(self.of(&member.name)),
                (None, Some(key)) => {
                    out.push_str(&hub_js::stringify(&JsValue::String((*key).clone())));
                    out.push_str(if self.is_compact { ":" } else { ": " });
                }
                (None, None) => {}
            }
            self.value(value, member.map(|member| &member.value), depth + 1, out);
            let is_last = place + 1 == entries.len();
            match member {
                _ if is_last => out.push_str(&closing),
                // The space after the last one is the one of the closing mark.
                Some(member) if at.is_some_and(|at| at + 1 < old.members.len()) => {
                    out.push_str(self.of(&member.tail));
                }
                _ => {}
            }
        }
        out.push(close);
    }
}

fn compact(document: &Document, out: &mut String) {
    match document {
        Document::Scalar(raw) => out.push_str(raw),
        Document::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                out.push_str(if index == 0 { "" } else { "," });
                compact(item, out);
            }
            out.push(']');
        }
        Document::Object(entries) => {
            out.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                out.push_str(if index == 0 { "" } else { "," });
                out.push_str(&hub_js::stringify(&JsValue::String(key.clone())));
                out.push(':');
                compact(item, out);
            }
            out.push('}');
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
    indented(document, "  ", depth, out);
}

fn indented(document: &Document, unit: &str, depth: usize, out: &mut String) {
    let indent = unit.repeat(depth + 1);
    let close = |out: &mut String, empty: bool, mark: char| {
        if !empty {
            out.push('\n');
            out.push_str(&unit.repeat(depth));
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
                indented(item, unit, depth + 1, out);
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
                indented(item, unit, depth + 1, out);
            }
            close(out, entries.is_empty(), '}');
        }
    }
}
