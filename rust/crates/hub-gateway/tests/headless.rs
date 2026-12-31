//! The binary against the gateway of 1.0.1, both driven by the SDK client over stdio. Needs
//! `node`, the SDK and `packages/gateway/dist`.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

fn repository() -> PathBuf {
    PathBuf::from(env!("AGENTHUB_REFERENCE"))
}

fn observe(fixture: &str, command: Value) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixture);
    let output = Command::new("node")
        .arg(script)
        .arg(command.to_string())
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
}

fn compare(fixture: &str) -> Value {
    let original = repository().join("packages/gateway/dist/gateway-cli.js");
    assert!(
        original.exists(),
        "falta {}: corré `npm run build` en la raíz del repositorio antes de las pruebas",
        original.display()
    );
    let expected = observe(fixture, json!(["node", original]));
    let actual = observe(fixture, json!([env!("CARGO_BIN_EXE_agenthub-gateway")]));
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(&actual[key], value, "{key}");
    }
    expected
}

#[test]
fn answers_a_client_as_1_0_1_does() {
    let seen = compare("gateway-client.mjs");
    // The server behind both gateways did answer.
    let echo = seen["echo"]["content"][0]["text"].as_str();
    assert!(echo.is_some_and(|text| text.contains("\"b\":1")), "{seen}");
}

#[test]
fn skills_from_disk_run_profiles_and_oauth_upstreams_match_1_0_1() {
    let seen = compare("gateway-features.mjs");
    assert_eq!(
        seen["oauth"]["first"]["content"][0]["text"], "from the remote server",
        "{}",
        seen["oauth"]
    );
    assert_eq!(seen["saved"]["access_token"], "fresh");
}
