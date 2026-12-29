//! The binary against the gateway of 1.0.1, both driven by the SDK client over stdio. Needs
//! `node`, the SDK and `packages/gateway/dist`.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn observe(command: Value) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gateway-client.mjs");
    let output = Command::new("node")
        .arg(script)
        .arg(command.to_string())
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
}

#[test]
fn answers_a_client_as_1_0_1_does() {
    let original = repository().join("packages/gateway/dist/gateway-cli.js");
    assert!(
        original.exists(),
        "falta {}: corré `npm run build` en la raíz del repositorio antes de las pruebas",
        original.display()
    );
    let expected = observe(json!(["node", original]));
    let actual = observe(json!([env!("CARGO_BIN_EXE_agenthub-gateway")]));
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(&actual[key], value, "{key}");
    }
}
