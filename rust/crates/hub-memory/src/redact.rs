//! Removal of credentials from a text before it is stored, sent to a model or published.

use std::path::Path;
use std::sync::LazyLock;

use regress::{Match, Regex};

pub const REDACTED: &str = "[secreto omitido]";
const OMITTED: &str = "[credencial omitida]";

struct Patterns {
    /// Tokens of providers with a fixed prefix; each match is replaced whole.
    tokens: Vec<Regex>,
    /// `user:password@host` in a URL or a connection string.
    url_password: Regex,
    labelled: Regex,
    authorization: Regex,
    /// JSON, headers and short tokens, which prose does not have.
    assigned: Regex,
    email: Regex,
    secret_file: Regex,
    /// A quoted key of JSON with its quoted value, which `labelled` does not reach.
    json_value: Regex,
    /// A private key whose closing line is missing: its header and the lines of base64 after it.
    open_key: Regex,
    /// The first and the last line of a private key.
    key_begin: Regex,
    key_end: Regex,
}

/// Without its patterns a text is replaced whole.
static PATTERNS: LazyLock<Option<Patterns>> = LazyLock::new(|| patterns().ok());

fn patterns() -> Result<Patterns, regress::Error> {
    let exact = Regex::new;
    let any_case = |pattern: &str| Regex::with_flags(pattern, "i");
    let tokens = [
        r"\b(?:AKIA|ASIA|AGPA|AIDA|AROA|ANPA)[0-9A-Z]{16}\b",
        r"\bgh[pousr]_[A-Za-z0-9]{36,255}\b",
        r"\bgithub_pat_[A-Za-z0-9_]{22,255}\b",
        r"\bglpat-[A-Za-z0-9_-]{20,}\b",
        r"\bxox[abposr]-[A-Za-z0-9-]{10,}\b",
        r"\bAIza[0-9A-Za-z_-]{35}\b",
        r"\bya29\.[0-9A-Za-z_-]{20,}\b",
        r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}\b",
        r"\b[rs]k_(?:live|test)_[A-Za-z0-9]{16,}\b",
        r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
    ];
    Ok(Patterns {
        tokens: tokens.into_iter().map(exact).collect::<Result<_, _>>()?,
        url_password: any_case(
            r"\b([a-z][a-z0-9+.-]{1,20}:\/\/[^\s:@/]{1,200}:)([^\s@/]{1,200})(@)",
        )?,
        labelled: any_case(
            r#"\b(password|passwd|pwd|contraseña|contrasena|clave|passphrase|secret|client[_ -]?secret|aws_secret_access_key|secret_access_key|api[_ -]?key|access[_ -]?token|token)(?![A-Za-z0-9_])(\s*[:=]\s*["']?)([^\s"']{6,200})"#,
        )?,
        authorization: any_case(r"\b(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+")?,
        assigned: any_case(
            r#"(["']?\b(?:password|passwd|pwd|secret|client[_-]?secret|api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|token|authorization|cookie|set-cookie)["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,;&}]+)"#,
        )?,
        email: exact(
            r"(?<![A-Za-z0-9._%+-])[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}",
        )?,
        secret_file: any_case(
            r"\.(pem|key|p12|pfx|ppk|jks|keystore|kdbx|ovpn|gpg|asc|env|tfvars|tfstate)$|^\.env(\..+)?$|^id_(rsa|dsa|ecdsa|ed25519)$",
        )?,
        json_value: any_case(
            r#"(["'](?:password|passwd|pwd|contraseña|contrasena|clave|passphrase|secret|client[_ -]?secret|aws_secret_access_key|secret_access_key|api[_ -]?key|access[_ -]?token|refresh[_ -]?token|id[_ -]?token|token)["']\s*:\s*)(["'])((?:\\.|(?!\2)[^\\\n])+)\2"#,
        )?,
        // A line shorter than 16 is the end of a key only when it follows at once, its length is a
        // multiple of 4 and it has a digit or a sign of base64, which a word does not.
        open_key: exact(
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?:\s*(?:Proc-Type|DEK-Info|Version|Comment|Charset):[^\n]*)*(?:\s*[A-Za-z0-9+/=]{16,})(?:\s+[A-Za-z0-9+/=]{16,})*(?:[^\S\n]*\r?\n[^\S\n]*(?=[A-Za-z+/=]*[0-9+/=])(?:[A-Za-z0-9+/=]{4}){1,3}(?![^\S\n]*\S))?",
        )?,
        key_begin: exact(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")?,
        key_end: exact(r"-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")?,
    })
}

/// `with` leaves a match as it is by answering `None`.
pub(crate) fn replace(
    text: &str,
    pattern: &Regex,
    mut with: impl FnMut(&Match) -> Option<String>,
) -> String {
    let mut replaced = String::with_capacity(text.len());
    let mut from = 0;
    for found in pattern.find_iter(text) {
        let Some(value) = with(&found) else { continue };
        replaced += &text[from..found.start()];
        replaced += &value;
        from = found.end();
    }
    replaced + &text[from..]
}

fn group<'t>(text: &'t str, found: &Match, index: usize) -> &'t str {
    found.group(index).map_or("", |range| &text[range])
}

/// Replaces every private key from its first line to the first closing line after it, in one pass
/// over each: a text that repeats a first line and never closes costs no more than any other.
fn replace_keys(text: &str, patterns: &Patterns, count: &mut usize) -> String {
    let mut ends = patterns.key_end.find_iter(text).peekable();
    let mut replaced = String::with_capacity(text.len());
    let mut from = 0;
    for begin in patterns.key_begin.find_iter(text) {
        if begin.start() < from {
            continue;
        }
        while ends.next_if(|end| end.start() < begin.end()).is_some() {}
        let Some(end) = ends.next() else {
            break;
        };
        *count += 1;
        replaced += &text[from..begin.start()];
        replaced += REDACTED;
        from = end.end();
    }
    replaced + &text[from..]
}

/// [`replace`] for a pattern with a bounded repetition, which JavaScript counts in UTF-16 units:
/// each character beyond the basic plane is matched as two. `with` receives the groups of a match
/// as they are in `text`.
fn replace_units(
    text: &str,
    pattern: &Regex,
    mut with: impl FnMut(&dyn Fn(usize) -> String) -> Option<String>,
) -> String {
    let wide = |char: char| char.len_utf16() == 2;
    let mut view = String::with_capacity(text.len());
    // For every boundary of `view`, the start and the end of the character of `text` it is in.
    let mut bounds = Vec::with_capacity(text.len() + 1);
    for (at, char) in text.char_indices() {
        let start = view.len();
        if wide(char) {
            view.push_str("\u{e000}\u{e000}");
        } else {
            view.push(char);
        }
        bounds.resize(view.len(), (at, at + char.len_utf8()));
        bounds[start] = (at, at);
    }
    bounds.push((text.len(), text.len()));
    let original = |range: std::ops::Range<usize>| bounds[range.start].0..bounds[range.end].1;
    let mut replaced = String::with_capacity(text.len());
    let mut from = 0;
    for found in pattern.find_iter(&view) {
        let group = |index: usize| {
            let range = found.group(index).map(original);
            range.map_or_else(String::new, |range| text[range].to_owned())
        };
        let Some(value) = with(&group) else { continue };
        let range = original(found.start()..found.end());
        replaced += &text[from..range.start.max(from)];
        replaced += &value;
        from = range.end;
    }
    replaced + &text[from..]
}

/// The value of a label has a digit, a symbol or both cases; «Clave: definir alcance» is prose.
fn looks_like_credential(value: &str) -> bool {
    let plain = |char: char| char.is_ascii_alphanumeric() || "áéíóúñÁÉÍÓÚÑ".contains(char);
    let has = |test: fn(&char) -> bool| value.chars().any(|char| test(&char));
    has(char::is_ascii_digit)
        || !value.chars().all(plain)
        || (has(char::is_ascii_lowercase) && has(char::is_ascii_uppercase))
}

/// The text without credentials, and how many were replaced.
pub fn secrets(text: &str) -> (String, usize) {
    let Some(patterns) = PATTERNS.as_ref() else {
        return (REDACTED.to_owned(), 1);
    };
    let mut count = 0;
    let mut result = replace_keys(text, patterns, &mut count);
    for token in &patterns.tokens {
        result = replace(&result, token, |_| {
            count += 1;
            Some(REDACTED.to_owned())
        });
    }
    result = replace_units(&result, &patterns.url_password, |group| {
        count += 1;
        Some(format!("{}{REDACTED}@", group(1)))
    });
    result = replace_units(&result, &patterns.labelled, |group| {
        let value = group(3);
        if REDACTED.starts_with(&value) || !looks_like_credential(&value) {
            return None;
        }
        count += 1;
        Some(format!("{}{}{REDACTED}", group(1), group(2)))
    });
    (result, count)
}

/// [`secrets`] for what arrives by mail, which also carries JSON and keys cut short.
pub fn mail(text: &str) -> (String, usize) {
    let (mut result, mut count) = secrets(text);
    let Some(patterns) = PATTERNS.as_ref() else {
        return (result, count);
    };
    result = replace(&result, &patterns.open_key, |_| {
        count += 1;
        Some(REDACTED.to_owned())
    });
    let json = result.clone();
    result = replace(&json, &patterns.json_value, |found| {
        if group(&json, found, 3) == REDACTED {
            return None;
        }
        count += 1;
        let quote = group(&json, found, 2);
        Some(format!(
            "{}{quote}{REDACTED}{quote}",
            group(&json, found, 1)
        ))
    });
    (result, count)
}

/// [`mail`] for the name of a file, which keeps its extension.
pub fn file_name(name: &str) -> (String, usize) {
    let extension = name.rfind('.').filter(|at| {
        let tail = &name[at + 1..];
        (1..=5).contains(&tail.len()) && tail.chars().all(|char| char.is_ascii_alphanumeric())
    });
    let (stem, extension) = name.split_at(extension.unwrap_or(name.len()));
    let (stem, count) = mail(stem);
    (stem + extension, count)
}

/// [`secrets`] for logs, where a credential can also be short or be in JSON or in a header.
pub fn diagnostics(text: &str) -> String {
    let Some(patterns) = PATTERNS.as_ref() else {
        return OMITTED.to_owned();
    };
    let text = secrets(text).0;
    let text = replace(&text, &patterns.authorization, |_| Some(OMITTED.to_owned()));
    replace(&text, &patterns.assigned, |found| {
        Some(format!("{}{OMITTED}", group(&text, found, 1)))
    })
}

/// `encodeURI`.
fn encode_uri(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded += &format!("%{byte:02X}");
        }
    }
    encoded
}

/// [`diagnostics`] for a public text: it also loses the addresses and the folder of the person.
pub fn report(text: &str, home: Option<&Path>) -> String {
    let Some(patterns) = PATTERNS.as_ref() else {
        return OMITTED.to_owned();
    };
    let text = diagnostics(text);
    let text = replace(&text, &patterns.email, |_| Some("[email]".to_owned()));
    let home = home.map(Path::to_string_lossy).unwrap_or_default();
    if home.encode_utf16().count() <= 3 {
        return text;
    }
    // As it is, in a file URL and escaped in JSON.
    let forward = home.replace('\\', "/");
    let spellings = [
        home.to_string(),
        encode_uri(&forward),
        forward,
        home.replace('/', "\\"),
        home.replace('\\', "\\\\"),
    ];
    spellings.iter().fold(text, |text, spelling| {
        let mut literal = String::new();
        for char in spelling.chars() {
            if r".*+?^${}()|[]\".contains(char) {
                literal.push('\\');
            }
            literal.push(char);
        }
        // Windows and macOS compare paths without case.
        match Regex::with_flags(&literal, "i") {
            Ok(pattern) => replace(&text, &pattern, |_| Some("~".to_owned())),
            Err(_) => text.replace(spelling, "~"),
        }
    })
}

/// Attachments that carry keys or secrets of an environment are never downloaded.
pub fn is_secret_file(name: &str) -> bool {
    let patterns = PATTERNS.as_ref();
    patterns.is_none_or(|patterns| patterns.secret_file.find(name).is_some())
}
