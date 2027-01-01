//! Text of a mail: its addresses, its body without quoted history and what an HTML part says.

use std::sync::LazyLock;

use hub_contracts::memory::trimmed;
use hub_contracts::schema::string as text_schema;
use regress::Regex;

use crate::redact::replace;

fn pattern(source: &str, flags: &str) -> Option<Regex> {
    Regex::with_flags(source, flags).ok()
}

macro_rules! patterns {
    ($($name:ident = $source:expr, $flags:expr;)*) => {
        $(static $name: LazyLock<Option<Regex>> = LazyLock::new(|| pattern($source, $flags));)*
    };
}

patterns! {
    QUOTED_NAME = r#"^"(.*)"$"#, "";
    ESCAPED = r"\\(.)", "";
    ATTRIBUTION = r"^\s*(on|el)\s.+\s(wrote|escribió)\s*:\s*$", "i";
    ORIGINAL = r"^\s*-{2,}\s*(original message|mensaje original)\s*-{2,}\s*$", "i";
    FROM_LINE = r"^\s*(from|de):\s.+$", "i";
    SENT_LINE = r"^\s*(sent|enviado|date|fecha):\s", "i";
    QUOTE_LINE = r"^\s*>", "";
    LINE_BREAK = r"<br\s*\/?>", "i";
    BLOCK_END = r"<\/(p|div|li|tr|h[1-6]|table|ul|ol)>", "i";
    ENTITY = r"&(#x[0-9a-f]{1,6}|#\d{1,7}|[a-z]+);", "i";
}

fn matches(pattern: &Option<Regex>, text: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.find(text).is_some())
}

/// Every match replaced by `with`, or the text as it is without the pattern.
fn swap(text: &str, pattern: &Option<Regex>, with: &str) -> String {
    match pattern {
        Some(pattern) => replace(text, pattern, |_| Some(with.to_owned())),
        None => text.to_owned(),
    }
}

#[derive(Clone)]
pub(super) struct Address {
    pub name: String,
    pub email: String,
}

/// The groups of `^(.*)<([^>]+)>\s*$` over a trimmed item. Read by hand: as a pattern it takes
/// quadratic time over a run of `<a`, and the sender of a message chooses its headers.
fn addressed(item: &str) -> Option<(&str, &str)> {
    let body = item.strip_suffix('>')?;
    let from = body.rfind('>').map_or(0, |at| at + 1);
    let line = body
        .find(['\n', '\r', '\u{2028}', '\u{2029}'])
        .unwrap_or(body.len());
    let mut openings = body.get(from..line)?.rmatch_indices('<');
    let at = from + openings.find(|(at, _)| from + at + 1 < body.len())?.0;
    Some((&body[..at], &body[at + 1..]))
}

/// An RFC 5322 address list as Gmail returns it, already decoded.
pub(super) fn addresses(value: &str) -> Vec<Address> {
    let mut items = Vec::new();
    let (mut current, mut quoted, mut angle) = (String::new(), false, false);
    for char in value.chars() {
        match char {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            _ => {}
        }
        if char == ',' && !quoted && !angle {
            items.push(std::mem::take(&mut current));
        } else {
            current.push(char);
        }
    }
    items.push(current);
    let valid = text_schema().email();
    let mut out: Vec<Address> = Vec::new();
    for item in &items {
        let item_trimmed = trimmed(item);
        let found = addressed(item_trimmed);
        let email = found.map_or(item.as_str(), |(_, email)| email);
        let email = hub_js::lower(trimmed(email)).into_owned();
        if valid.parse(Some(&email.as_str().into())).is_err() {
            continue;
        }
        let name = trimmed(found.map_or("", |(name, _)| name));
        let name = match QUOTED_NAME.as_ref().and_then(|form| form.find(name)) {
            Some(found) => found.group(1).map_or("", |range| &name[range]),
            None => name,
        };
        let name = match ESCAPED.as_ref() {
            Some(escaped) => replace(name, escaped, |found| {
                found.group(1).map(|range| name[range].to_owned())
            }),
            None => name.to_owned(),
        };
        let name = crate::data::head(trimmed(&name), 300).to_string_lossy();
        if !out.iter().any(|address| address.email == email) {
            out.push(Address { name, email });
        }
    }
    out
}

/// Runs of three or more line breaks become a blank line.
fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut breaks = 0;
    for char in text.chars() {
        breaks = if char == '\n' { breaks + 1 } else { 0 };
        if breaks <= 2 {
            out.push(char);
        }
    }
    out
}

/// Cuts the quoted history of a reply; forwarded content is kept.
pub(super) fn strip_quoted(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut kept = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let next = lines.get(at + 1).copied().unwrap_or_default();
        let joined = format!("{line} {}", trimmed(next));
        if matches(&ATTRIBUTION, line) || matches(&ATTRIBUTION, &joined) {
            break;
        }
        if matches(&ORIGINAL, line) {
            break;
        }
        let headed = || {
            let below = lines.iter().skip(at + 1).take(4);
            below.into_iter().any(|line| matches(&SENT_LINE, line))
        };
        if matches(&FROM_LINE, line) && headed() {
            break;
        }
        if !matches(&QUOTE_LINE, line) {
            kept.push(*line);
        }
    }
    collapse(&kept.join("\n"))
}

fn named(entity: &str) -> Option<&'static str> {
    Some(match entity {
        "nbsp" => " ",
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "laquo" => "«",
        "raquo" => "»",
        "ndash" => "–",
        "mdash" => "—",
        "hellip" => "…",
        "aacute" => "á",
        "eacute" => "é",
        "iacute" => "í",
        "oacute" => "ó",
        "uacute" => "ú",
        "ntilde" => "ñ",
        "Aacute" => "Á",
        "Eacute" => "É",
        "Iacute" => "Í",
        "Oacute" => "Ó",
        "Uacute" => "Ú",
        "Ntilde" => "Ñ",
        "uuml" => "ü",
        "iexcl" => "¡",
        "iquest" => "¿",
        _ => return None,
    })
}

/// The character of a numeric entity; a lone surrogate becomes U+FFFD.
fn numbered(entity: &str) -> Option<String> {
    let digits = entity.strip_prefix('#')?;
    let code = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse().ok()?,
    };
    (code > 0 && code <= 0x0010_ffff)
        .then(|| char::from_u32(code).unwrap_or('\u{fffd}').to_string())
}

// The markup is read by hand: a backtracking pattern takes quadratic time on a mail full of tags
// that never close, and anyone who writes to the mailbox chooses its content.

/// Where the next `needle` starts at or after `from`. The answer is kept while it lies ahead.
struct Ahead<'a> {
    text: &'a str,
    needle: &'a str,
    found: Option<usize>,
    searched: bool,
}

impl<'a> Ahead<'a> {
    fn new(text: &'a str, needle: &'a str) -> Self {
        Self {
            text,
            needle,
            found: None,
            searched: false,
        }
    }

    fn at(&mut self, from: usize) -> Option<usize> {
        let stale = self.found.is_some_and(|found| found < from);
        if !self.searched || stale {
            self.searched = true;
            self.found = self.text[from..].find(self.needle).map(|at| at + from);
        }
        self.found
    }
}

/// Whether what follows a tag name at `at` ends it, as `\b` tells.
fn ends_name(text: &str, at: usize) -> bool {
    let next = text.as_bytes().get(at);
    next.is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
}

/// `text` with every range `cut` answers from a `<` replaced by `with`. `cut` receives the text in
/// lowercase and the position of the `<`, in increasing order, and tells where the match ends.
fn cut_tags(text: &str, with: &str, mut cut: impl FnMut(&str, usize) -> Option<usize>) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for (at, _) in lower.match_indices('<') {
        if at < from {
            continue;
        }
        if let Some(end) = cut(&lower, at) {
            out.push_str(&text[from..at]);
            out.push_str(with);
            from = end;
        }
    }
    out + &text[from..]
}

/// `<(head|style|script)\b[\s\S]*?<\/\1>`.
fn drop_hidden(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut blocks = [
        ("<head", Ahead::new(&lower, "</head>")),
        ("<style", Ahead::new(&lower, "</style>")),
        ("<script", Ahead::new(&lower, "</script>")),
    ];
    cut_tags(html, "", |text, at| {
        blocks.iter_mut().find_map(|(open, close)| {
            let after = at + open.len();
            if !text[at..].starts_with(*open) || !ends_name(text, after) {
                return None;
            }
            close.at(after).map(|found| found + close.needle.len())
        })
    })
}

/// `<blockquote\b[^>]*>(?:(?!<blockquote\b)[\s\S])*?<\/blockquote>`: the innermost quotes.
fn drop_quotes(html: &str) -> String {
    const OPEN: &str = "<blockquote";
    const CLOSE: &str = "</blockquote>";
    let lower = html.to_ascii_lowercase();
    let opens: Vec<usize> = lower
        .match_indices(OPEN)
        .map(|(at, _)| at)
        .filter(|at| ends_name(&lower, at + OPEN.len()))
        .collect();
    let mut tag_end = Ahead::new(&lower, ">");
    let mut close = Ahead::new(&lower, CLOSE);
    cut_tags(html, "", |_, at| {
        let index = opens.binary_search(&at).ok()?;
        let body = tag_end.at(at + OPEN.len())? + 1;
        let end = close.at(body)?;
        let later = &opens[index + 1..];
        let nested = later.get(later.partition_point(|open| *open < body));
        nested
            .is_none_or(|open| *open > end)
            .then_some(end + CLOSE.len())
    })
}

/// Levels of quotes a mail loses one pass at a time, as 1.0.3 takes them.
const QUOTE_PASSES: usize = 16;

/// Runs [`drop_quotes`] while it changes something, at most [`QUOTE_PASSES`] times. Tells whether it
/// ran out of passes.
fn drop_quote_levels(value: &mut String) -> bool {
    for _ in 0..QUOTE_PASSES {
        let next = drop_quotes(value);
        if next == *value {
            return false;
        }
        *value = next;
    }
    true
}

/// Quoted history, level by level. A mail with more levels loses the well nested ones at once, and
/// quotes that only form out of the remains of others stop being looked for after some passes:
/// their tags are dropped with the rest and their text stays.
fn drop_history(mut value: String) -> String {
    if drop_quote_levels(&mut value) {
        value = drop_nested_quotes(&value);
        drop_quote_levels(&mut value);
    }
    value
}

/// Every well nested quote at once.
fn drop_nested_quotes(html: &str) -> String {
    const OPEN: &str = "<blockquote";
    const CLOSE: &str = "</blockquote>";
    let lower = html.to_ascii_lowercase();
    let mut tag_end = Ahead::new(&lower, ">");
    // The opening tags still unclosed, as their start and where their content begins.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut quotes: Vec<(usize, usize)> = Vec::new();
    for (at, _) in lower.match_indices('<') {
        let rest = &lower[at..];
        if rest.starts_with(OPEN) && ends_name(&lower, at + OPEN.len()) {
            // One written inside an opening tag belongs to that tag.
            if open.last().is_some_and(|&(_, body)| at < body) {
                continue;
            }
            if let Some(end) = tag_end.at(at + OPEN.len()) {
                open.push((at, end + 1));
            }
        } else if rest.starts_with(CLOSE)
            && open.last().is_some_and(|&(_, body)| at >= body)
            && let Some((start, _)) = open.pop()
        {
            while quotes.last().is_some_and(|&(inner, _)| inner > start) {
                quotes.pop();
            }
            quotes.push((start, at + CLOSE.len()));
        }
    }
    let mut out = String::with_capacity(html.len());
    let mut from = 0;
    for (start, end) in quotes {
        out.push_str(&html[from..start]);
        from = end;
    }
    out + &html[from..]
}

/// Where `<div[^>]+class="?[^">]*gmail_quote` starts.
fn gmail_quote(html: &str) -> Option<usize> {
    let lower = html.to_ascii_lowercase();
    let mut searched = 0;
    for (at, open) in lower.match_indices("<div") {
        // An earlier `<div` of the same tag covers everything a later one could match.
        if at < searched {
            continue;
        }
        let start = at + open.len();
        let end = lower[start..]
            .find('>')
            .map_or(lower.len(), |end| end + start);
        searched = end;
        let tag = &lower.as_bytes()[start..end];
        let (mut quote, mut value) = (None, None);
        for index in 0..tag.len() {
            if index > 0 && tag[..index].ends_with(b"class=") && index > "class=".len() {
                value = Some(index);
            }
            let in_value = value.is_some_and(|value| quote.is_none_or(|quote| value >= quote));
            if in_value && tag[index..].starts_with(b"gmail_quote") {
                return Some(at);
            }
            if tag[index] == b'"' {
                quote = Some(index);
            }
        }
    }
    None
}

/// `<li\b[^>]*>` as the mark of an item.
fn mark_items(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut tag_end = Ahead::new(&lower, ">");
    cut_tags(html, "- ", |text, at| {
        let item = text[at..].starts_with("<li") && ends_name(text, at + 3);
        item.then(|| tag_end.at(at + 3).map(|end| end + 1))?
    })
}

/// `<[^>]+>`.
fn drop_tags(html: &str) -> String {
    let mut tag_end = Ahead::new(html, ">");
    cut_tags(html, "", |_, at| {
        let end = tag_end.at(at + 1)?;
        (end > at + 1).then_some(end + 1)
    })
}

/// Drops head, style, script and quote blocks, keeps block boundaries as line breaks.
pub(super) fn html_to_text(html: &str) -> String {
    let mut value = drop_hidden(html);
    if let Some(start) = gmail_quote(&value) {
        value.truncate(start);
    }
    let value = drop_history(value);
    let value = swap(&value, &LINE_BREAK, "\n");
    let value = swap(&value, &BLOCK_END, "\n");
    let value = mark_items(&value);
    let value = drop_tags(&value);
    let value = match ENTITY.as_ref() {
        Some(entity) => replace(&value, entity, |found| {
            let name = found.group(1).map(|range| &value[range])?;
            match name.starts_with('#') {
                true => numbered(name),
                false => named(name).map(str::to_owned),
            }
        }),
        None => value,
    };
    tidy(&value)
}

/// Format characters that carry no text.
fn invisible(char: char) -> bool {
    matches!(char,
        '\u{34f}' | '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}' | '\u{feff}')
}

fn spacing(char: char) -> bool {
    matches!(
        char,
        ' ' | '\t' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// Drops invisible characters, folds runs of spaces and collapses blank lines.
pub(super) fn tidy(text: &str) -> String {
    let visible: String = text.chars().filter(|char| !invisible(*char)).collect();
    let lines: Vec<String> = visible
        .split('\n')
        .map(|line| {
            let mut folded = String::with_capacity(line.len());
            let mut run = false;
            for char in line.chars() {
                if !spacing(char) {
                    folded.push(char);
                } else if !run {
                    folded.push(' ');
                }
                run = spacing(char);
            }
            trimmed(&folded).to_owned()
        })
        .collect();
    collapse(&lines.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn an_address_is_split_as_its_pattern_splits_it() {
        let form = pattern(r"^(.*)<([^>]+)>\s*$", "").unwrap();
        let mut texts = vec![String::new()];
        for _ in 0..7 {
            texts = texts
                .iter()
                .flat_map(|text| ['<', '>', 'a', ' ', '\n'].map(|next| format!("{text}{next}")))
                .collect();
            for text in texts.iter().map(|text| trimmed(text)) {
                let found = form.find(text);
                let expected =
                    found.and_then(|found| Some((&text[found.group(1)?], &text[found.group(2)?])));
                assert_eq!(addressed(text), expected, "{text:?}");
            }
        }
    }

    #[test]
    fn a_header_of_openings_without_end_is_read_once() {
        let from = Instant::now();
        addresses(&"<a".repeat(500_000));
        addresses(&format!("{}>", "<".repeat(200_000)));
        assert!(from.elapsed() < Duration::from_secs(10));
    }
}
