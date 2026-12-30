//! Gateways of both versions over one outbox folder, as during an update. Needs `node`, the SDK
//! and `packages/gateway/dist`.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn run(job: Value) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/shared-outbox.mjs");
    let output = Command::new("node")
        .arg(script)
        .arg(job.to_string())
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&output.stderr)))
}

fn original() -> Value {
    let path = repository().join("packages/gateway/dist/gateway-cli.js");
    assert!(
        path.exists(),
        "falta {}: corré `npm run build` en la raíz del repositorio antes de las pruebas",
        path.display()
    );
    json!(["node", path])
}

#[test]
fn three_gateways_of_two_versions_send_each_delivery_once() {
    let rust = json!([env!("CARGO_BIN_EXE_agenthub-gateway")]);
    let seen = run(json!({
        "gateways": [rust, original(), rust],
        "deliveries": 150,
        "answerAfterMs": 5,
        "kill": null,
    }));
    assert_eq!(seen["left"], 0);
    let arrived = seen["arrived"].as_object().unwrap();
    assert_eq!(arrived.len(), 150);
    let repeated: Vec<_> = arrived.iter().filter(|(_, times)| **times != 1).collect();
    assert!(repeated.is_empty(), "{repeated:?}");
    // Both versions took part.
    for sender in ["rust", "node"] {
        assert!(
            seen["senders"][sender].as_u64() > Some(0),
            "{}",
            seen["senders"]
        );
    }
}

/// A gateway killed in the middle of a send leaves its delivery to the others. The one in flight
/// may reach the memory twice, never zero times.
#[test]
fn a_killed_gateway_leaves_its_deliveries_to_the_others() {
    let rust = json!([env!("CARGO_BIN_EXE_agenthub-gateway")]);
    for victim in [0, 1] {
        let seen = run(json!({
            "gateways": [rust, original()],
            "deliveries": 12,
            "answerAfterMs": 300,
            "kill": victim,
        }));
        assert_eq!(seen["left"], 0, "{victim}");
        let arrived = seen["arrived"].as_object().unwrap();
        assert_eq!(arrived.len(), 12, "{victim}");
        let twice = arrived.values().filter(|times| **times != 1).count();
        assert!(twice <= 1, "{victim}: {arrived:?}");
    }
}
