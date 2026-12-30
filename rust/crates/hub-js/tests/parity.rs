//! Differential cases recorded from the runtime of 1.0.1 (Electron 44.3.0, Node 24.20.0).

use hub_js::{
    Error, JSON_THREAD_STACK, JsString, JsValue, KeyOrder, MAX_DEPTH, canonical, iso_string,
    locale_compare, lower, normalize_timestamp, parse, parse_date, parse_date_in, stringify, upper,
    utf16_len, zone,
};
use serde_json::Value;

#[test]
fn json_parse_stringify_and_canonical_forms() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/json.json")).unwrap();
    for case in cases {
        let text = case["text"].as_str().unwrap();
        let parsed = parse(text);
        let Some(expected) = case["out"].as_str() else {
            assert!(parsed.is_err(), "accepted {text:?}");
            continue;
        };
        let value = parsed.unwrap_or_else(|error| panic!("{text:?}: {error}"));
        assert_eq!(stringify(&value), expected, "{text:?}");
        assert_eq!(
            canonical(&value, KeyOrder::Locale),
            case["locale"],
            "{text:?}"
        );
        assert_eq!(
            canonical(&value, KeyOrder::CodeUnits),
            case["units"],
            "{text:?}"
        );
    }
}

#[test]
fn nesting_is_bounded() {
    let nested = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
    assert!(parse(&nested(MAX_DEPTH)).is_ok());
    assert_eq!(parse(&nested(MAX_DEPTH + 1)), Err(Error::Depth));
    assert_eq!(parse(&"[".repeat(1_000_000)), Err(Error::Depth));
}

#[test]
fn deepest_values_fit_the_json_thread_stack() {
    let object = "{\"a\":".repeat(999) + "1" + &"}".repeat(999);
    let array = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
    let handle = std::thread::Builder::new()
        .stack_size(JSON_THREAD_STACK)
        .spawn(move || {
            for text in [object, array] {
                let value = parse(&text).unwrap();
                canonical(&value, KeyOrder::Locale);
                assert_eq!(JsValue::from(&value.to_serde()), value.clone());
            }
        })
        .unwrap();
    handle.join().unwrap();
}

#[test]
fn out_of_range_numbers_stay_numbers() {
    let value = parse(r#"{"a":1e400,"b":-1e400}"#).unwrap();
    let converted = value.to_serde();
    assert!(converted["a"].is_number() && converted["b"].is_number());
    assert_eq!(JsValue::from(&converted), value);
}

#[test]
fn case_mappings_over_every_scalar_value() {
    let cases: Value = serde_json::from_str(include_str!("fixtures/case.json")).unwrap();
    for code in 0..0x11_0000u32 {
        let Some(c) = char::from_u32(code) else {
            continue;
        };
        let text = c.to_string();
        let expected = |table: &str| {
            cases[table][code.to_string()]
                .as_str()
                .unwrap_or(&text)
                .to_owned()
        };
        assert_eq!(lower(&text), expected("lower"), "lower U+{code:04X}");
        assert_eq!(upper(&text), expected("upper"), "upper U+{code:04X}");
    }
    for word in cases["words"].as_array().unwrap() {
        let text = word[0].as_str().unwrap();
        assert_eq!(lower(text), word[1].as_str().unwrap(), "{text}");
        assert_eq!(upper(text), word[2].as_str().unwrap(), "{text}");
    }
}

#[test]
fn spanish_collation_order() {
    let expected: Vec<String> =
        serde_json::from_str(include_str!("fixtures/collate.json")).unwrap();
    for pair in expected.windows(2) {
        assert!(
            locale_compare(&pair[0], &pair[1]).is_le(),
            "{:?} > {:?}",
            pair[0],
            pair[1]
        );
    }
}

#[test]
fn timestamps() {
    let cases: Vec<(Value, Value)> =
        serde_json::from_str(include_str!("fixtures/timestamps.json")).unwrap();
    for (input, expected) in cases {
        let actual = normalize_timestamp(&JsValue::from(&input));
        match expected {
            Value::Null => assert_eq!(actual, Ok(None), "{input}"),
            Value::String(text) => assert_eq!(actual, Ok(Some(text)), "{input}"),
            _ => assert!(matches!(actual, Err(Error::InvalidDate(_))), "{input}"),
        }
    }
}

#[test]
fn strings_keep_lone_surrogates() {
    let value = parse("\"a\\ud800\"").unwrap();
    assert_eq!(
        value.as_str_units(),
        Some(&JsString::from_units(vec![0x61, 0xd800]))
    );
    assert_eq!(value.to_serde(), Value::String("a\u{fffd}".into()));
    assert_eq!(utf16_len("a👩"), 3);
}

#[test]
fn iso_round_trip_over_the_time_value_range() {
    let step = 8_640_000_000_000_000_i64 / 4_999;
    for i in -4_999..=4_999 {
        let millis = i * step + i % 1000;
        let text = iso_string(millis).unwrap();
        assert_eq!(parse_date(&text), Some(millis), "{text}");
    }
    assert_eq!(iso_string(8_640_000_000_000_001), None);
}

/// Skipped and repeated hours as `new Date` of Node resolves them.
#[test]
fn local_times_around_transitions() {
    let cases = [
        (
            "America/New_York",
            "2026-03-08T02:30:00",
            "2026-03-08T07:30:00.000Z",
        ),
        (
            "America/New_York",
            "2026-11-01T01:30:00",
            "2026-11-01T05:30:00.000Z",
        ),
        (
            "Europe/Madrid",
            "2026-03-29 02:30:00",
            "2026-03-29T01:30:00.000Z",
        ),
        (
            "America/Argentina/Buenos_Aires",
            "2026-12-29T12:00:00",
            "2026-12-29T15:00:00.000Z",
        ),
    ];
    for (name, local, utc) in cases {
        let tz = zone::zone(name).unwrap();
        let millis = parse_date_in(local, tz).unwrap();
        assert_eq!(iso_string(millis).as_deref(), Some(utc), "{name} {local}");
    }
    let tz = zone::zone("europe/madrid").unwrap();
    let noon = parse_date_in("2026-07-01T10:00:00Z", tz).unwrap();
    let civil = zone::civil(tz, noon).unwrap();
    assert_eq!((civil.hour, civil.day, civil.weekday), (12, 1, 3));
    assert_eq!(zone::zone("Mars/Base"), None);
}
