//! The resident assistants of the projects.

pub mod agenda;
pub mod cases;
pub mod clock;
pub mod context;
pub mod inbox;
pub mod jira;
pub mod notion;
pub mod notion_reader;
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

fn matches_one(pattern: &LazyLock<Option<Regex>>, c: char) -> bool {
    let mut buffer = [0; 4];
    let text = c.encode_utf8(&mut buffer);
    pattern.as_ref().is_some_and(|p| p.find(text).is_some())
}

fn without_marks(decomposed: &str) -> String {
    static MARKS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^\p{M}$", "u").ok());
    decomposed
        .chars()
        .filter(|c| !matches_one(&MARKS, *c))
        .collect()
}

/// The runs of letters and digits, joined by single spaces.
fn spaced(text: &str) -> String {
    static LETTERS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^[\p{L}\p{N}]$", "u").ok());
    text.split(|c| !matches_one(&LETTERS, c))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The lowercase words of a text without accents, joined by single spaces.
fn words(value: &str) -> String {
    let decomposed = DecomposingNormalizerBorrowed::new_nfkd().normalize(value);
    spaced(&without_marks(&decomposed).to_lowercase())
}

/// `value` in canonical decomposition, without accents.
fn unaccented(value: &str) -> String {
    without_marks(&DecomposingNormalizerBorrowed::new_nfd().normalize(value))
}
