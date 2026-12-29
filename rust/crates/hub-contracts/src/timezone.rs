//! Zone names as `Intl.DateTimeFormat` takes and reports them in the reference runtime.
//!
//! `zone_aliases.tsv` holds every name ICU reports differently from the tz database, plus the
//! legacy identifiers only ICU declares. `tests/fixtures/zones.mjs` regenerates it.

use chrono_tz::Tz;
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
    if let Ok(zone) = Tz::from_str_insensitive(name) {
        return Some(Cow::Borrowed(zone.name()));
    }
    offset(name).map(Cow::Owned)
}

pub fn is_valid(name: &str) -> bool {
    resolved_name(name).is_some()
}

/// The process zone, as `Intl.DateTimeFormat().resolvedOptions().timeZone` reports it: the `TZ`
/// variable when it names a zone, otherwise the zone of the system, otherwise `UTC`.
pub fn system() -> String {
    std::env::var("TZ")
        .ok()
        .and_then(|name| resolved_name(name.trim_start_matches(':')))
        .or_else(|| {
            iana_time_zone::get_timezone()
                .ok()
                .and_then(|name| resolved_name(&name))
        })
        .map_or_else(|| "UTC".to_owned(), Cow::into_owned)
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
