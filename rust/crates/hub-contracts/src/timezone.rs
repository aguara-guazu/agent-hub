//! Zone names as `Intl.DateTimeFormat` takes and reports them in the reference runtime.
//!
//! `zone_aliases.tsv` holds every name ICU reports differently from the tz database, plus the
//! legacy identifiers only ICU declares. `tests/fixtures/zones.mjs` regenerates it.

use hub_js::zone::{Tz, system_zone};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

static ALIASES: LazyLock<HashMap<String, &'static str>> = LazyLock::new(|| {
    include_str!("zone_aliases.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(name, canonical)| (name.to_ascii_lowercase(), canonical))
        .collect()
});

/// The name `resolvedOptions().timeZone` reports for an accepted name, `None` if it is rejected.
pub fn resolved_name(name: &str) -> Option<Cow<'static, str>> {
    if let Some(canonical) = ALIASES.get(&name.to_ascii_lowercase()) {
        return Some(Cow::Borrowed(canonical));
    }
    if let Some(known) = hub_js::zone::zone(name) {
        return Some(Cow::Borrowed(known.name()));
    }
    offset(name).map(Cow::Owned)
}

pub fn is_valid(name: &str) -> bool {
    resolved_name(name).is_some()
}

/// ICU identifiers absent from the tz database whose rules equal those of a declared zone.
/// The `SystemV` zones with daylight saving time have no such equivalent.
const EQUIVALENT: [(&str, &str); 8] = [
    ("Factory", "UTC"),
    ("SystemV/AST4", "Etc/GMT+4"),
    ("SystemV/CST6", "Etc/GMT+6"),
    ("SystemV/EST5", "Etc/GMT+5"),
    ("SystemV/HST10", "Etc/GMT+10"),
    ("SystemV/MST7", "Etc/GMT+7"),
    ("SystemV/PST8", "Etc/GMT+8"),
    ("SystemV/YST9", "Etc/GMT+9"),
];

/// Rules to compute with for an accepted name, `None` for fixed offsets and names without rules.
pub fn zone(name: &str) -> Option<Tz> {
    hub_js::zone::zone(name)
        .or_else(|| resolved_name(name).and_then(|canonical| hub_js::zone::zone(&canonical)))
        .or_else(|| {
            let (_, known) = EQUIVALENT
                .iter()
                .find(|(legacy, _)| legacy.eq_ignore_ascii_case(name))?;
            hub_js::zone::zone(known)
        })
}

/// Offset east of UTC in milliseconds that an accepted name has at an instant.
///
/// `None` for names without rules (see [`zone`]). A caller that schedules work must report such a
/// failure with the zone name: it must neither skip the run silently nor fall back to UTC.
pub fn offset_millis(name: &str, utc: i64) -> Option<i64> {
    if let Some(known) = zone(name) {
        return hub_js::zone::offset_millis(known, utc);
    }
    let fixed = offset(name)?;
    let part = |at: std::ops::Range<usize>| fixed.get(at)?.parse::<i64>().ok();
    let sign = if fixed.starts_with('-') { -1 } else { 1 };
    Some(sign * (part(1..3)? * 60 + part(4..6)?) * 60_000)
}

/// The process zone, as `Intl.DateTimeFormat().resolvedOptions().timeZone` reports it.
pub fn system() -> String {
    let name = system_zone().name();
    resolved_name(name).map_or_else(|| name.to_owned(), Cow::into_owned)
}

/// `±hh`, `±hhmm` and `±hh:mm`, with either minus sign, normalized to `±hh:mm`.
fn offset(name: &str) -> Option<String> {
    let (sign, rest) = match name.chars().next()? {
        '+' => ('+', &name[1..]),
        '-' => ('-', &name[1..]),
        '\u{2212}' => ('-', &name['\u{2212}'.len_utf8()..]),
        _ => return None,
    };
    let digits = match rest.len() {
        2 | 4 => Cow::Borrowed(rest),
        5 if rest.as_bytes().get(2) == Some(&b':') => {
            Cow::Owned(format!("{}{}", rest.get(..2)?, rest.get(3..)?))
        }
        _ => return None,
    };
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours: u8 = digits.get(..2)?.parse().ok()?;
    let minutes: u8 = digits
        .get(2..)
        .filter(|m| !m.is_empty())
        .unwrap_or("00")
        .parse()
        .ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    let sign = if hours == 0 && minutes == 0 {
        '+'
    } else {
        sign
    };
    Some(format!("{sign}{hours:02}:{minutes:02}"))
}
