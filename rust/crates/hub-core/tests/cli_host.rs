//! The host of the runs of the command line programs: what it passes on and what it ends.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn host(script: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_agenthub-core"))
        .args(["cli-host", "/bin/sh", "-c", script])
        .env("AGENTHUB_TOKEN", "synthetic")
        .env("AGENTHUB_RESIDENT_TURN", "1")
        .env("ELECTRON_RUN_AS_NODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn alive(pid: &str) -> bool {
    let status = Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status();
    status.unwrap().success()
}

fn gone(pid: &str) -> bool {
    let limit = Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        if Instant::now() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[test]
fn input_output_environment_and_code_pass_through() {
    let script = r#"cat; echo "[${AGENTHUB_TOKEN-none}][${AGENTHUB_RESIDENT_TURN-none}][${ELECTRON_RUN_AS_NODE-none}]"; echo oops >&2; exit 7"#;
    let mut child = host(script);
    let mut input = child.stdin.take().unwrap();
    writeln!(input, r#"{{"stdin":"uno\n"}}"#).unwrap();
    writeln!(input, r#"{{"stdin":"dos\n","end":true}}"#).unwrap();
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    let mut errors = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut errors)
        .unwrap();
    assert_eq!(output, "uno\ndos\n[none][1][none]\n");
    assert_eq!(errors, "oops\n");
    assert_eq!(child.wait().unwrap().code(), Some(7));
}

/// The process the script leaves behind, which the script names in its first line.
fn started(child: &mut Child) -> String {
    let mut first = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut first)
        .unwrap();
    first.trim().to_owned()
}

#[test]
fn closing_the_pipe_ends_what_the_program_started() {
    // It ignores the request to leave, so only the kill ends it.
    let mut child = host("trap '' TERM; sleep 60 & echo $!; wait");
    let left = started(&mut child);
    assert!(alive(&left));
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(1));
    assert!(gone(&left));
}

#[test]
fn a_line_that_is_not_a_message_ends_the_program() {
    let mut child = host("sleep 60 & echo $!; wait");
    let left = started(&mut child);
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "nada").unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(1));
    assert!(gone(&left));
}

#[test]
fn what_the_program_leaves_behind_ends_with_it() {
    let mut child = host("sleep 60 >/dev/null 2>&1 & echo $!");
    let left = started(&mut child);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert!(gone(&left));
}

#[test]
fn a_variable_that_is_not_text_does_not_stop_the_host() {
    use std::os::unix::ffi::OsStrExt as _;
    let mut child = Command::new(env!("CARGO_BIN_EXE_agenthub-core"))
        .args(["cli-host", "/bin/sh", "-c", "echo ok"])
        .env("RARO", std::ffi::OsStr::from_bytes(b"a\xffb"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // The host ends the program when its input closes.
    let _input = child.stdin.take();
    let mut output = String::new();
    let mut pipe = child.stdout.take().unwrap();
    pipe.read_to_string(&mut output).unwrap();
    assert_eq!(output, "ok\n");
    assert_eq!(child.wait().unwrap().code(), Some(0));
}
