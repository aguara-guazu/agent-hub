//! Memory and Jira mirror of an isolated 1.0.1 hub through both gateways. Needs `node` and the
//! `dist` of the packages; the hub runs under `sandbox-exec`.

#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

fn scenario(command: &[&str]) -> Value {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/memory-e2e.mjs"))
        .arg(json!(command).to_string())
        .env(
            "REPOSITORY",
            manifest.join("../../..").canonicalize().unwrap(),
        )
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| unreachable!("{}", String::from_utf8_lossy(&output.stderr)))
}

#[test]
fn the_memory_holds_the_same_through_both_gateways_and_after_a_repeated_delivery() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let original = manifest.join("../../../packages/gateway/dist/gateway-cli.js");
    let old = scenario(&["node", original.to_str().unwrap()]);
    let new = scenario(&[env!("CARGO_BIN_EXE_agenthub-gateway")]);

    for seen in [&old, &new] {
        assert_eq!(seen["operations"], json!(["finish_notes", "sync_tasks"]));
        assert_eq!(seen["once"], seen["twice"]);
        let edited = &seen["once"]["tasks"][0]["task"];
        assert_eq!(edited["title"], "Edited while the hub was away", "{edited}");
    }
    assert_eq!(old["once"], new["once"]);
    assert_eq!(old["online"]["tasks"], new["online"]["tasks"]);
}
