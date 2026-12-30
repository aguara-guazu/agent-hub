use icu_casemap::CaseMapper;
use icu_collator::{Collator, CollatorBorrowed, options::CollatorOptions};
use icu_locale_core::{LanguageIdentifier, locale};
use std::{borrow::Cow, cmp::Ordering, sync::LazyLock};

/// Below this scalar the toolchain tables and the ICU data map identically.
const STABLE_CASE: char = '\u{250}';

static COLLATOR: LazyLock<Option<CollatorBorrowed<'static>>> =
    LazyLock::new(|| Collator::try_new(locale!("es").into(), CollatorOptions::default()).ok());

/// `String.prototype.toLowerCase`, with the Unicode version of the ICU data.
pub fn lower(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        Cow::Owned(text.to_ascii_lowercase())
    } else if text.chars().all(|c| c < STABLE_CASE) {
        Cow::Owned(text.to_lowercase())
    } else {
        CaseMapper::new().lowercase_to_string(text, &LanguageIdentifier::UNKNOWN)
    }
}

/// `String.prototype.toUpperCase`, with the Unicode version of the ICU data.
pub fn upper(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        Cow::Owned(text.to_ascii_uppercase())
    } else {
        CaseMapper::new().uppercase_to_string(text, &LanguageIdentifier::UNKNOWN)
    }
}

/// `a.localeCompare(b)` in Spanish, the language of the program, whichever the computer has: only
/// the place of the ñ changes. The stored hashes depend on this order.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    // The collation data is compiled in; code point order only covers a corrupt build.
    COLLATOR
        .as_ref()
        .map_or_else(|| a.cmp(b), |collator| collator.compare(a, b))
}

/// `String.prototype.length`.
/// The order of `Array.prototype.sort` without a comparator: UTF-16 code units, where a
/// supplementary character sorts before the private use area.
pub fn sort_compare(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}
