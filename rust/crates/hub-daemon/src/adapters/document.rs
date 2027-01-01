//! A JSON document that is edited and written back without the losses of `JSON.parse`: repeated
//! keys stay where they are and integers beyond the range of a double keep their digits.

use std::mem::discriminant;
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
    /// A result that does not read back as the document is replaced by [`Self::to_text`].
    pub fn to_text_over(&self, original: &str) -> String {
        let spliced = self.spliced(original);
        spliced
            .filter(|out| Self::parse(out).is_ok_and(|read| read == *self))
            .unwrap_or_else(|| self.to_text())
    }

    /// `None` when `original` is not JSON.
    fn spliced(&self, original: &str) -> Option<String> {
        hub_js::parse(original).ok()?;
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
        Some(out)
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
                // Of the entries of one name, first the one that says the same, then one of its
                // kind that shares something with it, then any.
                let mut taken = vec![false; old.members.len()];
                let mut found: Vec<_> = entries
                    .iter()
                    .map(|(key, value)| (Some(key), value, None))
                    .collect();
                for claim in [Claim::Same, Claim::Shares, Claim::Any] {
                    for (key, value, at) in &mut found {
                        if at.is_some() {
                            continue;
                        }
                        *at = (0..old.members.len())
                            .rev()
                            .filter(|&old_at| {
                                !taken[old_at] && old.members[old_at].key.as_ref() == *key
                            })
                            .map(|old_at| (old_at, &old.members[old_at].value.value))
                            .filter(|(_, old)| claim.accepts(value, old))
                            .max_by_key(|(_, old)| likeness(value, old))
                            .map(|(old_at, _)| old_at);
                        if let Some(at) = *at {
                            taken[at] = true;
                        }
                    }
                }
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
                        let at = rest
                            .iter()
                            .position(|member| Claim::Same.accepts(item, &member.value.value));
                        let at = at.map(|at| at + next);
                        next = at.map_or(next, |at| at + 1);
                        (None, item, at)
                    })
                    .collect();
                // Changed items take, between the ones that stayed, first an item that shares
                // something with them and then one of their kind.
                for claim in [Claim::Shares, Claim::Any] {
                    let mut after = 0;
                    for at in 0..found.len() {
                        if found[at].2.is_none() {
                            let until = found[at..].iter().find_map(|entry| entry.2);
                            let free = after..until.unwrap_or(old.members.len());
                            let item = found[at].1;
                            found[at].2 = free
                                .rev()
                                .map(|old_at| (old_at, &old.members[old_at].value.value))
                                .filter(|(_, old)| discriminant(*old) == discriminant(item))
                                .filter(|(_, old)| claim.accepts(item, old))
                                // Of two that are as alike, the first one.
                                .max_by_key(|(_, old)| likeness(item, old))
                                .map(|(old_at, _)| old_at);
                        }
                        after = found[at].2.map_or(after, |old_at| old_at + 1);
                    }
                }
                self.members(('[', ']'), &found, old, depth, out);
            }
            _ if self.is_compact => compact(document, out),
            _ => indented(document, self.unit, depth, false, out),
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

/// Which entry of the text an entry that is written may take its bytes from.
#[derive(Clone, Copy)]
enum Claim {
    Same,
    Shares,
    Any,
}

impl Claim {
    fn accepts(self, new: &Document, old: &Document) -> bool {
        match self {
            // An empty list or object says what another one does: it does not tell which is.
            Self::Same => new == old && !is_empty_container(new),
            Self::Shares => discriminant(new) == discriminant(old) && shared(new, old) > 0,
            Self::Any => true,
        }
    }
}

/// Whether both are of one kind, how many of the strings and numbers of `old` are in `new`, and
/// whether they say the same.
fn likeness(new: &Document, old: &Document) -> (bool, usize, bool) {
    let is_alike = discriminant(new) == discriminant(old);
    (is_alike, shared(new, old), new == old)
}

fn is_empty_container(document: &Document) -> bool {
    match document {
        Document::Scalar(_) => false,
        Document::Array(items) => items.is_empty(),
        Document::Object(entries) => entries.is_empty(),
    }
}

/// The strings, numbers and literals inside a value.
fn leaves<'a>(document: &'a Document, found: &mut Vec<&'a Document>) {
    match document {
        Document::Scalar(_) => found.push(document),
        Document::Array(items) => items.iter().for_each(|item| leaves(item, found)),
        Document::Object(entries) => {
            entries.iter().for_each(|(_, item)| leaves(item, found));
        }
    }
}

/// How many of the strings and numbers inside `old` are still inside `new`.
fn shared(new: &Document, old: &Document) -> usize {
    let (mut ours, mut theirs) = (Vec::new(), Vec::new());
    leaves(new, &mut ours);
    leaves(old, &mut theirs);
    theirs.iter().filter(|leaf| ours.contains(leaf)).count()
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
    indented(document, "  ", depth, true, out);
}

/// `as_javascript` puts the keys that are array indexes first.
fn indented(document: &Document, unit: &str, depth: usize, as_javascript: bool, out: &mut String) {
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
                indented(item, unit, depth + 1, as_javascript, out);
            }
            close(out, items.is_empty(), ']');
        }
        Document::Object(entries) => {
            out.push('{');
            let mut ordered: Vec<_> = entries.iter().collect();
            if as_javascript {
                ordered.sort_by_key(|(key, _)| property_rank(key));
            }
            for (index, (key, item)) in ordered.into_iter().enumerate() {
                separator(out, index);
                out.push_str(&hub_js::stringify(&JsValue::String(key.clone())));
                out.push_str(": ");
                indented(item, unit, depth + 1, as_javascript, out);
            }
            close(out, entries.is_empty(), '}');
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// Xorshift: the same documents in every run.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % sides as u64).unwrap_or_default()
        }

        fn space(&mut self) -> &'static str {
            const SPACES: [&str; 8] = ["", "", " ", "\t", "\n", "\r\n", "\n    ", "  \n\t"];
            SPACES[self.below(SPACES.len())]
        }
    }

    /// A value written at random. No two of its strings and numbers say the same.
    fn written(dice: &mut Dice, depth: usize, serial: &mut u32, out: &mut String) {
        *serial += 1;
        let kind = dice.below(if depth > 3 { 4 } else { 8 });
        match kind {
            0 => out.push_str(&format!("{serial}.50")),
            1 => out.push_str(&format!("\"caf\\u00e9 \\/ {serial}\"")),
            2 => out.push_str(&format!("1234567890123456{serial:04}")),
            3 => out.push_str(["true", "null", "1E400", "-0"][dice.below(4)]),
            _ => container(dice, kind < 6, depth, serial, out),
        }
    }

    fn container(
        dice: &mut Dice,
        is_object: bool,
        depth: usize,
        serial: &mut u32,
        out: &mut String,
    ) {
        out.push(if is_object { '{' } else { '[' });
        let size = dice.below(4);
        for at in 0..size {
            out.push_str(if at == 0 { "" } else { "," });
            out.push_str(dice.space());
            if is_object {
                // Few names, so that some repeat.
                let name = ["a", "b", "7", "1", "\\u00e9", "hooks"][dice.below(6)];
                out.push_str(&format!("\"{name}\"{}:{}", dice.space(), dice.space()));
            }
            written(dice, depth + 1, serial, out);
            out.push_str(dice.space());
        }
        if size == 0 {
            out.push_str(dice.space());
        }
        out.push(if is_object { '}' } else { ']' });
    }

    /// Adds, removes, changes or empties something, at any depth.
    fn change(dice: &mut Dice, document: &mut Document, serial: &mut u32) {
        *serial += 1;
        let added = Document::from_value(&JsValue::String(format!("new {serial}").as_str().into()));
        let added = match dice.below(3) {
            0 => Document::Object(vec![("inner".into(), Document::Array(vec![added]))]),
            _ => added,
        };
        match document {
            Document::Object(entries) => match dice.below(6) {
                0 => entries.push((format!("k{serial}").as_str().into(), added)),
                1 if !entries.is_empty() => {
                    entries.remove(dice.below(entries.len()));
                }
                2 => entries.clear(),
                3 if !entries.is_empty() => {
                    let at = dice.below(entries.len());
                    entries[at].1 = added;
                }
                _ if !entries.is_empty() => {
                    let at = dice.below(entries.len());
                    change(dice, &mut entries[at].1, serial);
                }
                _ => entries.push((format!("k{serial}").as_str().into(), added)),
            },
            Document::Array(items) => match dice.below(6) {
                0 => items.insert(dice.below(items.len() + 1), added),
                1 if !items.is_empty() => {
                    items.remove(dice.below(items.len()));
                }
                2 => items.clear(),
                _ if !items.is_empty() => {
                    let at = dice.below(items.len());
                    change(dice, &mut items[at], serial);
                }
                _ => items.push(added),
            },
            scalar => *scalar = added,
        }
    }

    /// Every value of a text, with the bytes that write it.
    fn parts<'a>(text: &'a str, node: &Node, found: &mut Vec<(Document, &'a str)>) {
        let bytes = text.get(node.start..node.end).expect("inside the text");
        found.push((node.value.clone(), bytes));
        for member in &node.members {
            parts(text, &member.value, found);
        }
    }

    fn values<'a>(document: &'a Document, found: &mut Vec<&'a Document>) {
        found.push(document);
        match document {
            Document::Scalar(_) => {}
            Document::Array(items) => items.iter().for_each(|item| values(item, found)),
            Document::Object(entries) => {
                entries.iter().for_each(|(_, item)| values(item, found));
            }
        }
    }

    #[test]
    fn random_changes_to_random_texts_keep_what_they_do_not_touch() {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15);
        let mut serial = 0;
        for _ in 0..5_000 {
            let mut original = dice.space().to_owned();
            let is_object = dice.below(4) > 0;
            container(&mut dice, is_object, 0, &mut serial, &mut original);
            original.push_str(dice.space());
            let mut document = Document::parse(&original).expect("a JSON text");
            for _ in 0..=dice.below(3) {
                change(&mut dice, &mut document, &mut serial);
            }
            let out = document.spliced(&original).expect("a JSON text");
            let read = Document::parse(&out);
            assert_eq!(
                read.ok().as_ref(),
                Some(&document),
                "{original:?} -> {out:?}"
            );

            let mut before = Vec::new();
            let mut reader = Reader {
                text: &original,
                at: 0,
            };
            parts(&original, &reader.node(), &mut before);
            let mut after = Vec::new();
            values(&document, &mut after);
            for (value, bytes) in &before {
                // Only a value that no other one says is known to be the same one. A list or
                // object without a numbered string or number may come to say what another did.
                let mut numbered = Vec::new();
                leaves(value, &mut numbered);
                let is_telling = numbered.iter().any(|leaf| {
                    !matches!(leaf, Document::Scalar(raw) if ["true", "null", "0"].contains(&raw.as_str()))
                });
                let is_one =
                    is_telling && before.iter().filter(|(other, _)| other == value).count() == 1;
                if is_one && after.contains(&value) {
                    assert!(out.contains(bytes), "{bytes:?}: {original:?} -> {out:?}");
                }
            }
        }
    }
}
