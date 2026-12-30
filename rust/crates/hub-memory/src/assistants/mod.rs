//! The resident assistants of the projects.

pub mod agenda;
pub mod cases;
pub mod clock;
pub mod context;
pub mod inbox;
pub mod jira;
pub mod portfolio;
pub mod settings;
pub mod signal;
pub mod signals;
pub mod slack;
pub mod teams;

use std::sync::LazyLock;

use icu_normalizer::DecomposingNormalizerBorrowed;
use regress::Regex;

/// `String.prototype.trim`.
fn trimmed(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

/// The lowercase words of a text without accents, joined by single spaces.
fn words(value: &str) -> String {
    static LETTERS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^[\p{L}\p{N}]$", "u").ok());
    static MARKS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^\p{M}$", "u").ok());
    let is = |pattern: &Option<Regex>, c: char| {
        let mut buffer = [0; 4];
        let text = c.encode_utf8(&mut buffer);
        pattern.as_ref().is_some_and(|p| p.find(text).is_some())
    };
    let decomposed = DecomposingNormalizerBorrowed::new_nfkd().normalize(value);
    let plain: String = decomposed.chars().filter(|c| !is(&MARKS, *c)).collect();
    plain
        .to_lowercase()
        .split(|c| !is(&LETTERS, c))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
