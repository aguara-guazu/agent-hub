//! `bridge.js` against the preload of 1.0.3. Needs `node` and `desktop/dist`.

#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

#[test]
fn the_page_finds_the_bridge_of_1_0_3() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ran = Command::new("node")
        .arg(here.join("tests/fixtures/bridge-reference.mjs"))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .env("BRIDGE", here.join("src/bridge.js"))
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let did: Value = serde_json::from_slice(&ran.stdout).unwrap();
    for (ours, theirs) in did["ours"]
        .as_array()
        .unwrap()
        .iter()
        .zip(did["theirs"].as_array().unwrap())
    {
        let (ours, theirs) = (ours.as_array().unwrap(), theirs.as_array().unwrap());
        for (at, theirs) in theirs.iter().enumerate() {
            assert_eq!(ours.get(at), Some(theirs), "step {at}");
        }
        assert_eq!(ours.len(), theirs.len());
    }
    let steps = did["theirs"][0].as_array().unwrap();
    assert_eq!(steps[0].as_array().unwrap().len(), 28);
    assert_eq!(
        did["own"],
        json!([
            ["call", "syncNow"],
            ["failure", "Error", "no core"],
            ["frozen", true],
            ["call", "openExternal", "http://core/x?y=1"],
            ["opened", null],
            ["call", "copy", "text"],
            ["call", "pickFile", "a.ahb"],
            ["call", "download", "place", "/api/file"],
            ["refused", "AbortError"],
        ])
    );
}
