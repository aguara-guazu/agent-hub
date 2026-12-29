use crate::{Error, JsValue};
use chrono::{DateTime, Days, Local, Offset, TimeZone};

const MS_PER_DAY: i64 = 86_400_000;
/// Largest magnitude of a time value (`TimeClip`).
const MAX_TIME: i64 = 8_640_000_000_000_000;

/// Epoch milliseconds of the ECMAScript Date Time String Format, also with a space separator.
///
/// The legacy forms V8 accepts beyond it are rejected; no caller of 1.0.1 produces them.
pub fn parse_date(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    let digits = |from: usize, len: usize| -> Option<i64> {
        let part = b.get(from..from + len)?;
        part.iter().try_fold(0, |acc, d| {
            d.is_ascii_digit().then(|| acc * 10 + i64::from(d - b'0'))
        })
    };
    let (year, mut at) = match b.first()? {
        sign @ (b'+' | b'-') => {
            let year = digits(1, 6)?;
            if *sign == b'-' && year == 0 {
                return None;
            }
            (if *sign == b'-' { -year } else { year }, 7)
        }
        _ => (digits(0, 4)?, 4),
    };
    let (mut month, mut day) = (1, 1);
    if b.get(at) == Some(&b'-') {
        month = digits(at + 1, 2)?;
        at += 3;
        if b.get(at) == Some(&b'-') {
            day = digits(at + 1, 2)?;
            at += 3;
        }
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // V8 rolls a day past the end of the month into the next one.
    let midnight = days_from_civil(year, month, day) * MS_PER_DAY;
    if at == b.len() {
        return clip(midnight);
    }
    if !matches!(b.get(at), Some(b'T' | b' ')) || b.get(at + 3) != Some(&b':') {
        return None;
    }
    let (hour, minute) = (digits(at + 1, 2)?, digits(at + 4, 2)?);
    // The space separator takes V8's legacy path, which reads years below 100 as two-digit years.
    let midnight = match (b[at], year) {
        (b' ', 0..=49) => days_from_civil(year + 2000, month, day) * MS_PER_DAY,
        (b' ', 50..=99) => days_from_civil(year + 1900, month, day) * MS_PER_DAY,
        _ => midnight,
    };
    at += 6;
    let (mut second, mut milli) = (0, 0);
    if b.get(at) == Some(&b':') {
        second = digits(at + 1, 2)?;
        at += 3;
        if b.get(at) == Some(&b'.') {
            at += 1;
            let start = at;
            while b.get(at).is_some_and(u8::is_ascii_digit) {
                at += 1;
            }
            if at == start {
                return None;
            }
            let fraction = b[start..at].iter().chain(b"00").take(3);
            milli = fraction.fold(0, |acc, d| acc * 10 + i64::from(d - b'0'));
        }
    }
    if hour > 24 || minute > 59 || second > 59 || (hour == 24 && minute + second + milli > 0) {
        return None;
    }
    let wall = midnight + ((hour * 60 + minute) * 60 + second) * 1000 + milli;
    let offset = match b.get(at) {
        // A date-time without zone is local time.
        None => {
            let naive = DateTime::from_timestamp_millis(wall)?.naive_utc();
            // In a skipped hour the offset in force before the transition applies.
            // The order of the two candidates of a repeated hour is not relied upon.
            let found = Local.from_local_datetime(&naive);
            let candidates = [found.earliest(), found.latest()];
            let utc = match candidates
                .iter()
                .flatten()
                .map(DateTime::timestamp_millis)
                .min()
            {
                Some(utc) => utc,
                None => {
                    let before = naive.checked_sub_days(Days::new(1))?;
                    let offset = Local
                        .from_local_datetime(&before)
                        .earliest()?
                        .offset()
                        .fix();
                    wall - i64::from(offset.local_minus_utc()) * 1000
                }
            };
            return clip(utc);
        }
        Some(b'Z' | b'z') if at + 1 == b.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            let colon = usize::from(b.get(at + 3) == Some(&b':'));
            let (h, m) = (digits(at + 1, 2)?, digits(at + 3 + colon, 2)?);
            if at + 5 + colon != b.len() || h > 23 || m > 59 {
                return None;
            }
            (h * 60 + m) * 60_000 * if *sign == b'+' { 1 } else { -1 }
        }
        _ => return None,
    };
    clip(wall - offset)
}

fn clip(millis: i64) -> Option<i64> {
    (-MAX_TIME..=MAX_TIME).contains(&millis).then_some(millis)
}

/// Days since 1970-01-01 in the proleptic Gregorian calendar; `day` may exceed the month.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// `Date.prototype.toISOString`; `None` outside the time value range.
pub fn iso_string(millis: i64) -> Option<String> {
    let millis = clip(millis)?;
    let (year, month, day) = civil_from_days(millis.div_euclid(MS_PER_DAY));
    let time = millis.rem_euclid(MS_PER_DAY);
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{year:+07}")
    };
    Some(format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        time / 3_600_000,
        time / 60_000 % 60,
        time / 1000 % 60,
        time % 1000
    ))
}

/// The `ts()` SQL function: `null` and `''` stay null, anything else becomes an ISO string.
pub fn normalize_timestamp(value: &JsValue) -> Result<Option<String>, Error> {
    let (millis, shown) = match value {
        JsValue::Null => return Ok(None),
        JsValue::String(text) if text.units().is_empty() => return Ok(None),
        JsValue::String(text) => {
            let text = text.to_string_lossy();
            (parse_date(&text), text)
        }
        // `TimeClip` of the specification; the cast truncates toward zero.
        JsValue::Number(x) => (
            (x.is_finite() && x.abs() <= 8.64e15).then_some(*x as i64),
            crate::format_number(*x),
        ),
        other => (None, crate::stringify(other)),
    };
    millis
        .and_then(iso_string)
        .map(Some)
        .ok_or(Error::InvalidDate(shown))
}
