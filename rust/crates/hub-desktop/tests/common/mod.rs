//! Runs the modules of 1.0.3 over a scenario. Needs `node` and `desktop/dist`.

#![allow(clippy::unwrap_used, dead_code)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

pub fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

pub fn command() -> Command {
    let mut node = Command::new("node");
    node.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/desktop-reference.mjs"))
        .env("REPOSITORY", repository())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    node
}

pub fn reference(input: &Value) -> Value {
    answer(command(), input)
}

/// What the modules of the desktop do over each scenario.
pub fn modules(scenarios: &[Value]) -> Vec<Value> {
    let mut node = Command::new("node");
    node.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/modules-reference.mjs"))
        .env("REPOSITORY", repository())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let answers = answer(node, &Value::Array(scenarios.to_vec()));
    answers.as_array().unwrap().clone()
}

fn answer(mut command: Command, input: &Value) -> Value {
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.to_string().as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "the reference failed");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// A folder of its own, removed when dropped.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Self {
        let folder = std::env::temp_dir().join(format!("hub-desktop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder.canonicalize().unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
