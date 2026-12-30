//! `open_shared_event` against `SharedEvents.receive` of 1.0.1: outcome, status, message and stored payload.

use std::error::Error;
use std::path::PathBuf;
use std::process::Command;

use hub_contracts::Secret;
use hub_js::JsValue;
use hub_net::{EventContext, open_shared_event};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn fixture() -> TestResult<JsValue> {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let output = std::env::temp_dir().join(format!("agenthub-events-1.0.1-{}", std::process::id()));
    let status = Command::new("node")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/build-reference.mjs"))
        .arg(&repository)
        .arg(&output)
        .current_dir(&repository)
        .status()?;
    if !status.success() {
        return Err("no se pudo armar el código de 1.0.1".into());
    }
    let result = Command::new("node")
        .arg(output.join("node/events.mjs"))
        .output()?;
    let _ = std::fs::remove_dir_all(output);
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).into_owned().into());
    }
    Ok(hub_js::parse(std::str::from_utf8(&result.stdout)?)?)
}

fn text(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .and_then(|units| units.to_utf8())
}

fn number(value: &JsValue, key: &str) -> f64 {
    match value.get(key) {
        Some(JsValue::Number(number)) => *number,
        _ => f64::NAN,
    }
}

fn document(case: &JsValue, key: &str) -> TestResult<Option<JsValue>> {
    Ok(text(case, key)
        .map(|body| hub_js::parse(&body))
        .transpose()?)
}

#[test]
fn shared_events_are_accepted_as_in_1_0_1() -> TestResult {
    let data = fixture()?;
    let key = Secret::new(text(&data, "key").ok_or("key")?);
    let recovery_id = text(&data, "recovery_id").ok_or("recovery_id")?;
    let now = number(&data, "now") as i64;
    let Some(JsValue::Array(cases)) = data.get("results") else {
        return Err("results".into());
    };
    let mut differences = Vec::new();
    for case in cases {
        let name = text(case, "name").ok_or("name")?;
        let written = text(case, "event").ok_or("event")?;
        let event = hub_js::parse(&written)?;
        let policy = document(case, "policy")?;
        let current = document(case, "current")?.ok_or("current")?;
        let archive = document(case, "archive")?;
        let current_hash = text(case, "current_hash").ok_or("current_hash")?;
        let context = EventContext {
            policy: policy.as_ref(),
            current: &current,
            current_hash: &current_hash,
            recovery_id: &recovery_id,
            key: Some(&key),
            archive: archive.as_ref(),
        };
        let accepted = matches!(case.get("ok"), Some(JsValue::Bool(true)));
        match open_shared_event(&event, written.len(), &context, now) {
            Ok(opened) => {
                let stored = case
                    .get("stored")
                    .and_then(JsValue::as_str_units)
                    .map(|units| String::from_utf16_lossy(units.units()));
                let produced = hub_js::stringify(&opened.payload);
                if !accepted {
                    let message = text(case, "message").unwrap_or_default();
                    differences.push(format!("{name}: Rust accepts, 1.0.1: {message}"));
                } else if stored.as_deref() != Some(produced.as_str()) {
                    differences.push(format!("{name}: stored {stored:?}, Rust {produced}"));
                }
            }
            Err(error) => {
                let status = number(case, "status");
                let message = text(case, "message").unwrap_or_default();
                // Schema failures carry the issues of each implementation; only their status is compared.
                let schema = message.starts_with('[') || message.contains(": ");
                if accepted
                    || f64::from(error.status) != status
                    || (status != 500.0 && !schema && error.message != message)
                {
                    differences.push(format!(
                        "{name}: Rust {} {}, 1.0.1 {status} {message}",
                        error.status, error.message
                    ));
                }
            }
        }
    }
    assert!(cases.len() > 70, "faltan casos: {}", cases.len());
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}
