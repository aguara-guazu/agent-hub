//! Zone names accepted by `new Intl.DateTimeFormat('en', { timeZone })`.

use chrono_tz::Tz;

/// The process zone, as `Intl.DateTimeFormat().resolvedOptions().timeZone` reports it.
pub fn system() -> String {
    iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".to_owned())
}

pub fn is_valid(name: &str) -> bool {
    offset(name) || named(name)
}

fn named(name: &str) -> bool {
    Tz::from_str_insensitive(name).is_ok()
}

/// `±hh`, `±hhmm` and `±hh:mm`.
fn offset(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(['+', '-']) else {
        return false;
    };
    let digits: Option<Vec<u8>> = match rest.len() {
        2 | 4 => rest
            .bytes()
            .map(|b| b.is_ascii_digit().then(|| b - b'0'))
            .collect(),
        5 if rest.as_bytes().get(2) == Some(&b':') => rest
            .bytes()
            .enumerate()
            .filter(|(i, _)| *i != 2)
            .map(|(_, b)| b.is_ascii_digit().then(|| b - b'0'))
            .collect(),
        _ => None,
    };
    digits.is_some_and(|d| {
        let pair = |at: usize| {
            d.get(at)
                .zip(d.get(at + 1))
                .map_or(0, |(tens, ones)| tens * 10 + ones)
        };
        pair(0) <= 23 && pair(2) <= 59
    })
}
