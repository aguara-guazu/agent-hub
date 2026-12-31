//! Legacy gateway detection and process identity against 1.0.1. Needs `node` and
//! `packages/gateway/dist`.

#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

use hub_gateway::legacy_gateways::{legacy_gateways, process_list};
use hub_gateway::native_process::{Inspection, inspect_native_process};
use serde_json::{Value, json};

const APP: &str = "/Applications/Agent Hub.app/Contents/MacOS/Agent Hub";

fn listing() -> String {
    let at = |pid: u32, args: &str| format!("{pid:>5} Tue Dec  9 08:05:00 2026     {args}");
    [
        at(10, &format!("{APP} --agenthub-headless gateway --agent a")),
        at(
            11,
            &format!("{APP} --agenthub-headless gateway --agenthub-memory-hook"),
        ),
        at(12, &format!("{APP} --agenthub-headless chat")),
        at(
            13,
            "/bin/zsh -c /x.app/Contents/MacOS/x --agenthub-headless",
        ),
        at(
            14,
            "/runtime/versions/1/A.app/Contents/MacOS/A --agenthub-headless",
        ),
        at(15, &format!("{APP} --agenthub-headless=1")),
        at(16, "relative.app/Contents/MacOS/x --agenthub-headless"),
        at(99, &format!("{APP} --agenthub-headless")),
        "something else".to_owned(),
        String::new(),
    ]
    .join("\n")
}

fn original(listing: &str, pids: &[u32]) -> Value {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let job = json!({ "listing": listing, "runtime": "/runtime", "self": 99, "pids": pids });
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/processes.mjs"))
        .arg(job.to_string())
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

fn shown(found: hub_gateway::legacy_gateways::LegacyGateways) -> Value {
    let processes: Vec<Value> = found
        .processes
        .iter()
        .map(|process| {
            json!({ "pid": process.pid, "started": process.started, "kind": process.kind.as_str() })
        })
        .collect();
    let mut value = json!({ "count": processes.len(), "processes": processes });
    if let Some(error) = found.error {
        value["error"] = error.into();
    }
    value
}

#[tokio::test]
async fn processes_are_read_as_1_0_1_reads_them() {
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let mut gone = Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    let pids = [child.id(), gone.id()];
    let listed = listing();
    let unreadable = format!("{listed}\nbroken --agenthub-headless");
    for listing in [&listed, &unreadable] {
        let expected = original(listing, &pids);
        let found = legacy_gateways(Some("/runtime"), Ok(listing), 99);
        assert_eq!(shown(found), expected["legacy"]);
    }

    let expected = original(&listed, &pids);
    let Inspection::Running(running) = inspect_native_process(pids[0]).await else {
        unreachable!("the child is running");
    };
    assert_eq!(
        json!({ "parent": running.parent, "started": running.started, "command": running.command }),
        expected["processes"][0]
    );
    assert_eq!(inspect_native_process(pids[1]).await, Inspection::Exited);
    assert_eq!(expected["processes"][1], Value::Null);
    assert!(!process_list().await.unwrap().is_empty());
    child.kill().unwrap();
    child.wait().unwrap();
}
