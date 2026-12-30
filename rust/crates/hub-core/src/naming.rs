//! Names under which the tools reach the clients: `<server>_<tool>`, within 64 characters once the
//! client adds its own prefix.

use hub_contracts::memory::trimmed;
use std::collections::HashSet;

use hub_contracts::core::sha256;

/// What is left of 64 after the longest prefix, the one of Claude Code.
const MAX_LEN: usize = 64 - "mcp__hub__".len();

fn segment(value: &str) -> String {
    let lowered = hub_js::lower(trimmed(value));
    let words = lowered
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|word| !word.is_empty());
    let joined = words.collect::<Vec<_>>().join("_");
    match joined.chars().next() {
        None => "x".to_owned(),
        Some(first) if first.is_ascii_digit() => format!("t_{joined}"),
        Some(_) => joined,
    }
}

/// `base` shortened to leave room for `suffix`.
fn fitted(base: &str, suffix: &str) -> String {
    let room = MAX_LEN - suffix.len();
    let head = base.get(..room).unwrap_or(base);
    format!("{}{suffix}", head.trim_end_matches('_'))
}

/// A name that is not in `taken`. A name too long ends in a digest of the whole one, so it is the
/// same in every computation.
pub fn exposed_name(server: &str, tool: &str, taken: &HashSet<String>) -> String {
    let mut base = format!("{}_{}", segment(server), segment(tool));
    if base.len() > MAX_LEN {
        let digest = sha256(format!("{server}/{tool}").as_bytes());
        base = fitted(&base, &format!("_{}", &digest[..6]));
    }
    let mut name = base.clone();
    let mut number = 2;
    while taken.contains(&name) {
        name = fitted(&base, &format!("_{number}"));
        number += 1;
    }
    name
}
