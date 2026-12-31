//! The identity of a process on Windows against 1.0.3, which asks WMI. Needs `node` and
//! `packages/gateway/dist`.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::Path;
use std::process::{Command, Stdio};

use hub_gateway::native_process::{Inspection, inspect_native_process};
use serde_json::{Value, json};

#[tokio::test]
async fn a_process_is_told_as_1_0_3_tells_it() {
    let waits = |text: &str| {
        let mut waiting = Command::new("node");
        waiting.args(["-e", "process.stdin.resume()", text]);
        waiting.stdin(Stdio::piped()).spawn().unwrap()
    };
    let mut children = [waits("one"), waits("two \"quoted\"")];
    // The answer of PowerShell reaches 1.0.3 in the characters of the console, without these.
    let accents = "\u{f1}and\u{fa} \u{1f916}";
    let mut accented = waits(accents);
    let mut gone = Command::new("node").args(["-e", "0"]).spawn().unwrap();
    gone.wait().unwrap();
    let mut pids: Vec<u32> = children.iter().map(std::process::Child::id).collect();
    // The last three are of the system, or of nobody.
    pids.extend([std::process::id(), gone.id(), 4, pids[0] + 1, u32::MAX - 3]);

    let gateway = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../packages/gateway/dist");
    let gateway = gateway.join("native-process.js").canonicalize().unwrap();
    let script = "const { inspectNativeProcess } = await import(process.argv[1])\n\
        const told = []\n\
        for (const pid of process.argv.slice(2)) told.push(await inspectNativeProcess(+pid) ?? null)\n\
        console.log(JSON.stringify(told))";
    let address = format!(
        "file:///{}",
        gateway.to_str().unwrap().trim_start_matches(r"\\?\")
    );
    let output = Command::new("node")
        .args(["--input-type=module", "-e", script, &address])
        .args(pids.iter().map(u32::to_string))
        .output()
        .unwrap();
    let told: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();

    for (pid, told) in pids.iter().zip(told) {
        let found = match inspect_native_process(*pid).await {
            Inspection::Running(found) => json!({
                "parent": found.parent, "started": found.started, "command": found.command,
            }),
            Inspection::Exited | Inspection::Unavailable => Value::Null,
        };
        assert_eq!(found, told, "{pid}");
    }
    assert_eq!(inspect_native_process(gone.id()).await, Inspection::Exited);
    let Inspection::Running(found) = inspect_native_process(accented.id()).await else {
        panic!("it waits");
    };
    assert!(found.command.contains(accents), "{}", found.command);
    for child in children.iter_mut().chain([&mut accented]) {
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
