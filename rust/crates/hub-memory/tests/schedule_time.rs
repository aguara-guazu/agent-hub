//! The wall-clock arithmetic of this crate and of 1.0.3 over the same cases. Needs `node` and the
//! compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::process::Command;

use common::{fixtures, repository};
use hub_js::{JsValue, parse, parse_date};
use hub_memory::schedules::time::{
    Grace, Recurrence, grace_deadline, last_occurrence_up_to, local_iso, next_occurrence,
};
use serde_json::{Value, json};

/// Zones without changes, with them in both hemispheres, with a change at midnight and with one of
/// half an hour; each with the local dates of its changes of 2026.
const ZONES: [(&str, [&str; 2]); 5] = [
    (
        "America/Argentina/Buenos_Aires",
        ["2026-03-08", "2026-12-31"],
    ),
    ("America/New_York", ["2026-03-08", "2026-11-01"]),
    ("America/Santiago", ["2026-04-05", "2026-09-06"]),
    ("Europe/Madrid", ["2026-03-29", "2026-10-25"]),
    ("Australia/Lord_Howe", ["2026-04-05", "2026-10-04"]),
];

fn cases() -> Vec<Value> {
    const HOUR: i64 = 3_600_000;
    let times = [
        "00:00", "00:30", "01:00", "01:45", "02:00", "02:15", "02:30", "03:00", "23:30",
    ];
    let mut cases = Vec::new();
    for (zone, changes) in ZONES {
        for date in changes {
            let around = parse_date(&format!("{date}T00:00:00.000Z")).unwrap();
            for step in -20..20 {
                let at = around + step * 3 * HOUR + 17_000;
                cases.push(json!({ "ask": "iso", "at": at, "zone": zone }));
                for (index, time) in times.iter().enumerate() {
                    if (step + index as i64).rem_euclid(3) != 0 {
                        continue;
                    }
                    let daily = match index % 3 {
                        0 => json!({ "type": "daily", "time": time, "weekdays": [1, 5, 7] }),
                        _ => json!({ "type": "daily", "time": time }),
                    };
                    cases.push(
                        json!({ "ask": "next", "recurrence": daily, "after": at, "zone": zone }),
                    );
                    for back in [0, 5, 30, 400] {
                        cases.push(json!({ "ask": "last", "recurrence": daily, "from": at - back * HOUR, "now": at, "zone": zone }));
                    }
                    cases.push(json!({ "ask": "grace", "scheduled": at, "policy": "until_local_time", "minutes": 90, "until": time, "zone": zone, "next": null }));
                }
            }
        }
        let now = parse_date("2026-07-15T12:34:56.789Z").unwrap();
        let interval = json!({ "type": "interval", "minutes": 45 });
        let once = json!({ "type": "once", "at": "2026-07-15T12:00:00-03:00" });
        for recurrence in [interval, once.clone()] {
            for offset in [-100 * HOUR, -HOUR, 0, HOUR, 100 * HOUR] {
                let after = now + offset;
                cases.push(json!({ "ask": "next", "recurrence": recurrence, "after": after, "zone": zone }));
                cases.push(json!({ "ask": "next", "recurrence": recurrence, "after": after, "zone": zone, "anchor": now }));
                cases.push(json!({ "ask": "last", "recurrence": recurrence, "from": after, "now": now, "zone": zone }));
                cases.push(json!({ "ask": "last", "recurrence": recurrence, "from": now, "now": after, "zone": zone }));
            }
        }
        // The instant of a one-off itself, and a week without another enabled day.
        let at = parse_date("2026-07-15T15:00:00.000Z").unwrap();
        cases.push(json!({ "ask": "next", "recurrence": once, "after": at, "zone": zone }));
        cases.push(
            json!({ "ask": "last", "recurrence": once, "from": at, "now": at, "zone": zone }),
        );
        let weekly = json!({ "type": "daily", "time": "23:30", "weekdays": [3] });
        cases.push(json!({ "ask": "last", "recurrence": weekly, "from": now - 400 * HOUR, "now": now, "zone": zone }));
        for (policy, next) in [
            ("minutes", None),
            ("until_next", Some(now + HOUR)),
            ("until_next", None),
            ("until_local_time", None),
        ] {
            cases.push(json!({ "ask": "grace", "scheduled": now, "policy": policy, "minutes": 90, "until": null, "zone": zone, "next": next }));
        }
    }
    cases
}

fn answer(case: &Value) -> Value {
    let zone = case["zone"].as_str().unwrap();
    let instant = |key: &str| case[key].as_i64();
    let recurrence = || Recurrence::read(&JsValue::from(&case["recurrence"])).unwrap();
    match case["ask"].as_str().unwrap() {
        "next" => json!(next_occurrence(
            &recurrence(),
            instant("after").unwrap(),
            zone,
            instant("anchor")
        )),
        "last" => json!(last_occurrence_up_to(
            &recurrence(),
            instant("from").unwrap(),
            instant("now").unwrap(),
            zone
        )),
        "grace" => {
            let grace = match case["policy"].as_str().unwrap() {
                "until_next" => Grace::UntilNext,
                "until_local_time" => Grace::UntilLocalTime(case["until"].as_str()),
                _ => Grace::Minutes(instant("minutes").unwrap()),
            };
            json!(grace_deadline(
                instant("scheduled").unwrap(),
                grace,
                zone,
                instant("next")
            ))
        }
        _ => json!(local_iso(instant("at").unwrap(), zone)),
    }
}

#[test]
fn wall_clock_matches_the_reference() {
    let folder = std::env::temp_dir().join(format!("schedule-time-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("cases.json");
    let cases = cases();
    std::fs::write(&file, serde_json::to_vec(&cases).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("schedule-time-reference.mjs"))
        .arg(&file)
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    let Ok(JsValue::Array(expected)) = parse(&text) else {
        panic!("{text}");
    };
    assert_eq!(expected.len(), cases.len());
    let different: Vec<_> = cases
        .iter()
        .zip(&expected)
        .filter_map(|(case, expected)| {
            let (ours, theirs) = (answer(case), expected.to_serde());
            let same = match (ours.as_f64(), theirs.as_f64()) {
                (Some(ours), Some(theirs)) => ours == theirs,
                _ => ours == theirs,
            };
            (!same).then(|| format!("{case} -> {ours}, 1.0.3 {theirs}"))
        })
        .collect();
    assert!(cases.len() > 2000, "only {} cases", cases.len());
    assert!(
        different.is_empty(),
        "{} of {}:\n{}",
        different.len(),
        cases.len(),
        different
            .iter()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
