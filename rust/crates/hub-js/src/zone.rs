//! Time zone operations over the IANA database embedded by `chrono-tz`.
//!
//! The operating system only names the current zone; its rules are never read.

use crate::date::{MS_PER_DAY, civil_from_days, clip, days_from_civil};
use chrono::{DateTime, Offset, TimeZone};

pub use chrono_tz::Tz;

/// A wall-clock reading in the proleptic Gregorian calendar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millisecond: u32,
    /// Sunday is 0.
    pub weekday: u32,
}

/// Zone by IANA identifier or alias, ignoring ASCII case.
pub fn zone(name: &str) -> Option<Tz> {
    Tz::from_str_insensitive(name).ok()
}

/// The `TZ` variable when it names a zone, otherwise the zone of the system, otherwise UTC.
pub fn system_zone() -> Tz {
    let variable = std::env::var("TZ").ok();
    variable
        .as_deref()
        .and_then(|name| zone(name.trim_start_matches(':')))
        .or_else(|| {
            iana_time_zone::get_timezone()
                .ok()
                .and_then(|name| zone(&name))
        })
        .unwrap_or(Tz::UTC)
}

/// Offset east of UTC in milliseconds in force at an instant.
pub fn offset_millis(zone: Tz, utc: i64) -> Option<i64> {
    let instant = DateTime::from_timestamp_millis(clip(utc)?)?.naive_utc();
    let offset = zone.offset_from_utc_datetime(&instant).fix();
    Some(i64::from(offset.local_minus_utc()) * 1000)
}

/// Instant of a wall-clock time given as milliseconds counted as if it were UTC.
///
/// A repeated time resolves to its first occurrence; a skipped one takes the offset in force
/// before the transition.
pub fn local_to_utc(zone: Tz, wall: i64) -> Option<i64> {
    let naive = DateTime::from_timestamp_millis(wall)?.naive_utc();
    let found = zone.from_local_datetime(&naive);
    let earliest = [found.earliest(), found.latest()]
        .iter()
        .flatten()
        .map(DateTime::timestamp_millis)
        .min();
    let utc = match earliest {
        Some(utc) => utc,
        None => wall - offset_millis(zone, wall - MS_PER_DAY)?,
    };
    clip(utc)
}

/// Midnight UTC of a day; `day` may exceed the month.
pub fn midnight(year: i64, month: u32, day: i64) -> i64 {
    days_from_civil(year, i64::from(month), day) * MS_PER_DAY
}

/// Wall-clock fields of an instant in a zone.
pub fn civil(zone: Tz, utc: i64) -> Option<Civil> {
    let wall = utc.checked_add(offset_millis(zone, utc)?)?;
    let days = wall.div_euclid(MS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let time = wall.rem_euclid(MS_PER_DAY);
    let part = |value: i64| u32::try_from(value).ok();
    Some(Civil {
        year,
        month: part(month)?,
        day: part(day)?,
        hour: part(time / 3_600_000)?,
        minute: part(time / 60_000 % 60)?,
        second: part(time / 1000 % 60)?,
        millisecond: part(time % 1000)?,
        weekday: part((days + 4).rem_euclid(7))?,
    })
}
