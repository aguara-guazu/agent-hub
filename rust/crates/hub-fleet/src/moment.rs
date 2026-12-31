//! The time as the statuses tell it.

use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn now_ms() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

pub(crate) fn iso(millis: i64) -> String {
    hub_js::iso_string(millis).unwrap_or_default()
}

pub(crate) fn now() -> String {
    iso(now_ms())
}
