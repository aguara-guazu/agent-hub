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
    ADDRESSED = r"^(.*)<([^>]+)>\s*$", "";
    QUOTED_NAME = r#"^"(.*)"$"#, "";
    ESCAPED = r"\\(.)", "";
    ATTRIBUTION = r"^\s*(on|el)\s.+\s(wrote|escribió)\s*:\s*$", "i";
    ORIGINAL = r"^\s*-{2,}\s*(original message|mensaje original)\s*-{2,}\s*$", "i";
    FROM_LINE = r"^\s*(from|de):\s.+$", "i";
    SENT_LINE = r"^\s*(sent|enviado|date|fecha):\s", "i";
    QUOTE_LINE = r"^\s*>", "";
    HIDDEN = r"<(head|style|script)\b[\s\S]*?<\/\1>", "i";
    GMAIL_QUOTE = r#"<div[^>]+class="?[^">]*gmail_quote"#, "i";
    BLOCKQUOTE = r"<blockquote\b[^>]*>(?:(?!<blockquote\b)[\s\S])*?<\/blockquote>", "i";
    LINE_BREAK = r"<br\s*\/?>", "i";
    BLOCK_END = r"<\/(p|div|li|tr|h[1-6]|table|ul|ol)>", "i";
    ITEM = r"<li\b[^>]*>", "i";
    TAG = r"<[^>]+>", "";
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
        let found = ADDRESSED.as_ref().and_then(|form| form.find(item_trimmed));
        let group = |index: usize| {
            let range = found.as_ref().and_then(|found| found.group(index));
            range.map(|range| &item_trimmed[range])
        };
        let email = group(2).unwrap_or(item);
        let email = hub_js::lower(trimmed(email)).into_owned();
        if valid.parse(Some(&email.as_str().into())).is_err() {
            continue;
        }
        let name = trimmed(group(1).unwrap_or_default());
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

/// Drops head, style, script and quote blocks, keeps block boundaries as line breaks.
pub(super) fn html_to_text(html: &str) -> String {
    let mut value = swap(html, &HIDDEN, "");
    if let Some(found) = GMAIL_QUOTE.as_ref().and_then(|quote| quote.find(&value)) {
        value.truncate(found.start());
    }
    loop {
        let next = swap(&value, &BLOCKQUOTE, "");
        if next == value {
            break;
        }
        value = next;
    }
    let value = swap(&value, &LINE_BREAK, "\n");
    let value = swap(&value, &BLOCK_END, "\n");
    let value = swap(&value, &ITEM, "- ");
    let value = swap(&value, &TAG, "");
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
