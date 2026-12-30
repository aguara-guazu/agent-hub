//! Wall-clock arithmetic for schedules. Instants are UTC milliseconds; a zone, by the name the
//! system reports, only matters when a local wall time is read or built.

use hub_contracts::timezone::offset_millis;
use hub_js::{JsValue, iso_string, parse_date};

use crate::data::{string, truthy};

pub(super) const MINUTE: i64 = 60_000;
const DAY: i64 = 86_400_000;

/// When a schedule runs. Days of the week go from 1, Monday, to 7.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recurrence {
    Once {
        at: String,
    },
    Daily {
        hour: u32,
        minute: u32,
        weekdays: Option<Vec<u32>>,
    },
    Interval {
        minutes: i64,
    },
}

impl Recurrence {
    /// The stored JSON of a recurrence; `None` when it is not one.
    pub fn read(value: &JsValue) -> Option<Self> {
        let number = |value: &JsValue| match value {
            JsValue::Number(number) if number.fract() == 0.0 => Some(*number as i64),
            _ => None,
        };
        match string(value.get("type"))?.as_str() {
            "once" => Some(Self::Once {
                at: string(value.get("at"))?,
            }),
            "daily" => {
                let time = string(value.get("time"))?;
                let (hour, minute) = time.split_once(':')?;
                let weekdays = match value.get("weekdays") {
                    Some(JsValue::Array(days)) => Some(
                        days.iter()
                            .filter_map(|day| u32::try_from(number(day)?).ok())
                            .collect(),
                    ),
                    other if truthy(other) => return None,
                    _ => None,
                };
                Some(Self::Daily {
                    hour: hour.parse().ok()?,
                    minute: minute.parse().ok()?,
                    weekdays,
                })
            }
            "interval" => Some(Self::Interval {
                minutes: number(value.get("minutes")?).filter(|minutes| *minutes > 0)?,
            }),
            _ => None,
        }
    }
}

/// The local clock at `utc`, to the minute, counted as if it were UTC.
fn wall(utc: i64, zone: &str) -> Option<i64> {
    let local = utc.checked_add(offset_millis(zone, utc)?)?;
    Some(local.div_euclid(MINUTE) * MINUTE)
}

/// Days since 1970 of the local date at `utc`.
pub(super) fn local_day(utc: i64, zone: &str) -> Option<i64> {
    Some(wall(utc, zone)?.div_euclid(DAY))
}

/// First instant at which the local clock reads `hour:minute` on a local day. A repeated hour
/// resolves to its first occurrence; a skipped one to the first valid instant after the gap.
pub(super) fn local_instant(day: i64, hour: u32, minute: u32, zone: &str) -> Option<i64> {
    let target = day * DAY + (i64::from(hour) * 60 + i64::from(minute)) * MINUTE;
    let offset_at = |utc: i64| Some(wall(utc, zone)? - utc.div_euclid(MINUTE) * MINUTE);
    // Offsets a day before and after bound any transition near the target.
    let mut candidates = [
        target - offset_at(target - DAY)?,
        target - offset_at(target + DAY)?,
    ];
    candidates.sort_unstable();
    for candidate in candidates {
        if wall(candidate, zone)? == target {
            return Some(candidate);
        }
    }
    let [mut low, mut high] = candidates;
    while low < high {
        let middle = (low + high).div_euclid(2 * MINUTE) * MINUTE;
        if wall(middle, zone)? >= target {
            high = middle;
        } else {
            low = middle + MINUTE;
        }
    }
    Some(low)
}

/// `yyyy-mm-ddThh:mm:ss±hh:mm` with the offset of the zone at that instant.
pub fn local_iso(utc: i64, zone: &str) -> Option<String> {
    let local = wall(utc, zone)?;
    let offset = (local - utc.div_euclid(MINUTE) * MINUTE) / MINUTE;
    let text = iso_string(local)?;
    let sign = if offset < 0 { '-' } else { '+' };
    let seconds = utc.div_euclid(1000).rem_euclid(60);
    Some(format!(
        "{}:{seconds:02}{sign}{:02}:{:02}",
        text.get(..16)?,
        offset.abs() / 60,
        offset.abs() % 60
    ))
}

fn enabled_on(day: i64, weekdays: Option<&[u32]>) -> bool {
    // 1970-01-01 was a Thursday.
    let weekday = (day + 3).rem_euclid(7) + 1;
    weekdays.is_none_or(|days| days.iter().any(|&day| i64::from(day) == weekday))
}

/// Next occurrence strictly after `after`, `None` when there is none. `anchor` is the previous
/// occurrence of an interval.
pub fn next_occurrence(
    recurrence: &Recurrence,
    after: i64,
    zone: &str,
    anchor: Option<i64>,
) -> Option<i64> {
    match recurrence {
        Recurrence::Once { at } => parse_date(at).filter(|&at| at > after),
        Recurrence::Interval { minutes } => {
            let step = minutes * MINUTE;
            Some(match anchor {
                None => after + step,
                Some(anchor) => anchor + ((after - anchor).div_euclid(step) + 1) * step,
            })
        }
        Recurrence::Daily {
            hour,
            minute,
            weekdays,
        } => {
            let start = local_day(after, zone)?;
            (start..start + 9)
                .filter(|&day| enabled_on(day, weekdays.as_deref()))
                .filter_map(|day| local_instant(day, *hour, *minute, zone))
                .find(|&instant| instant > after)
        }
    }
}

/// Latest occurrence in `from..=now`, `None` when none was missed.
pub fn last_occurrence_up_to(
    recurrence: &Recurrence,
    from: i64,
    now: i64,
    zone: &str,
) -> Option<i64> {
    match recurrence {
        Recurrence::Once { at } => parse_date(at).filter(|&at| at >= from && at <= now),
        _ if from > now => None,
        Recurrence::Interval { minutes } => {
            let step = minutes * MINUTE;
            Some(from + (now - from).div_euclid(step) * step)
        }
        Recurrence::Daily {
            hour,
            minute,
            weekdays,
        } => {
            let today = local_day(now, zone)?;
            // A week back finds the latest enabled weekday, however long the machine was off.
            (0..8)
                .map(|back| today - back)
                .filter(|&day| enabled_on(day, weekdays.as_deref()))
                .filter_map(|day| local_instant(day, *hour, *minute, zone))
                .find(|&instant| instant <= now)
                .filter(|&instant| instant >= from)
        }
    }
}

/// Until when a lost occurrence may still run.
#[derive(Clone, Copy, Debug)]
pub enum Grace<'a> {
    Minutes(i64),
    /// Until the following occurrence.
    UntilNext,
    /// Until `hh:mm` of the local day of the occurrence.
    UntilLocalTime(Option<&'a str>),
}

/// Latest instant at which the occurrence of `scheduled_for` may run; `None` without a limit.
pub fn grace_deadline(
    scheduled_for: i64,
    grace: Grace<'_>,
    zone: &str,
    next: Option<i64>,
) -> Option<i64> {
    match grace {
        Grace::UntilNext => next,
        Grace::UntilLocalTime(until) => {
            let (hour, minute) = until.unwrap_or("23:59").split_once(':')?;
            let day = local_day(scheduled_for, zone)?;
            local_instant(day, hour.parse().ok()?, minute.parse().ok()?, zone)
        }
        Grace::Minutes(minutes) => Some(scheduled_for + minutes * MINUTE),
    }
}
