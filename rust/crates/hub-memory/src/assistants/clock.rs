//! Working hours of a profile in its own time zone.

use hub_contracts::timezone;
use hub_js::iso_string;
use serde_json::Value;

const DAY_MS: i64 = 86_400_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalClock {
    pub working: bool,
    /// `yyyy-mm-dd` in the zone of the profile.
    pub date: String,
}

/// `profile` is a parsed profile. A range that ends before it starts belongs to the day it started
/// on. `None` for a zone without rules.
pub fn local_clock(profile: &Value, now: i64) -> Option<LocalClock> {
    let zone = profile["timezone"].as_str()?;
    let local = now.checked_add(timezone::offset_millis(zone, now)?)?;
    let text = iso_string(local)?;
    let (date, time) = (text.get(..10)?, text.get(11..16)?);
    let (start, end) = (profile["start"].as_str()?, profile["end"].as_str()?);
    let wraps = end < start;
    // 1970-01-01 was a Thursday; days are numbered from Sunday.
    let day = (local.div_euclid(DAY_MS) + 4).rem_euclid(7);
    let weekday = if wraps && time < end {
        (day + 6) % 7
    } else {
        day
    };
    let listed = profile["weekdays"]
        .as_array()
        .is_some_and(|days| days.iter().any(|d| d.as_f64() == Some(weekday as f64)));
    let inside = if wraps {
        time >= start || time < end
    } else {
        time >= start && time < end
    };
    Some(LocalClock {
        working: listed && inside,
        date: date.to_owned(),
    })
}
