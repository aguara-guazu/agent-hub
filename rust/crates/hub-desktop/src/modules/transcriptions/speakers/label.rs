//! `speaker-window.ts`: the name in the text of a picture.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use hub_contracts::memory::trimmed;
use regress::Regex;

fn compiled(source: &str) -> Option<Regex> {
    Regex::with_flags(source, "iu").ok()
}

static MARKED_BEFORE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    compiled(r"^(?:speaking|active speaker|hablando|orador activo)\s*[:：]\s*(.+)$")
});
static MARKED_AFTER: LazyLock<Option<Regex>> =
    LazyLock::new(|| compiled(r"^(.+?)\s+(?:is speaking|está hablando)[.!]?$"));
static NAME: LazyLock<Option<Regex>> =
    LazyLock::new(|| compiled(r"^[\p{L}][\p{L}\p{M} .'’-]{1,79}$"));
static NOT_A_NAME: LazyLock<Option<Regex>> = LazyLock::new(|| {
    compiled(
        r"^(?:you|tú|vos|me|unknown|anonymous|speaker|anónimo|participante|chat|mute|participants|speaking|compartir|silenciar)\b",
    )
});
static SPACES: LazyLock<Option<Regex>> = LazyLock::new(|| compiled(r"\s+"));

fn group<'a>(pattern: &LazyLock<Option<Regex>>, text: &'a str) -> Option<&'a str> {
    let found = pattern.as_ref()?.find(text)?;
    found.group(1).map(|range| &text[range])
}

fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.find(text).is_some())
}

/// The only name that the lines of `text` hold. A `tile` is the label of one participant, where a
/// line is a name without saying that it talks.
#[must_use]
pub fn speaker_label(text: &str, tile: bool) -> Option<String> {
    let mut names = BTreeSet::new();
    for line in text.split('\n') {
        let value = trimmed(line);
        let marked = group(&MARKED_BEFORE, value).or_else(|| group(&MARKED_AFTER, value));
        let name = trimmed(marked.unwrap_or(if tile { value } else { "" }));
        let words = SPACES
            .as_ref()
            .map_or(0, |spaces| spaces.find_iter(name).count() + 1);
        if matches(&NAME, name) && words <= 6 && !matches(&NOT_A_NAME, name) {
            names.insert(name.to_owned());
        }
    }
    match names.len() {
        1 => names.pop_first(),
        _ => None,
    }
}
