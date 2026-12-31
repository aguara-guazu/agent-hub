//! What Node does to its process, against the reference.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use std::process::Command;

/// Tells its own limit, after what a program of ours does first.
const TELLS: &str = "AGENTHUB_TELLS_ITS_LIMIT";

fn limit() -> String {
    let shell = Command::new("/bin/sh").args(["-c", "ulimit -n"]).output();
    String::from_utf8(shell.unwrap().stdout).unwrap()
}

/// This same case, or Node, begun with a limit of 256 files and `hard` for the furthest.
fn begun_with(hard: &str, program: &str, arguments: &[&str]) -> String {
    let start = format!(r#"ulimit -Hn {hard}; ulimit -Sn 256; exec "$0" "$@""#);
    let output = Command::new("/bin/sh")
        .args(["-c", &start, program])
        .args(arguments)
        .env(TELLS, "1")
        .output()
        .unwrap();
    let said = String::from_utf8(output.stdout).unwrap();
    let told = said.lines().find_map(|line| line.split("limit:").nth(1));
    told.unwrap_or_default().trim().to_owned()
}

#[test]
fn as_many_files_as_node_can_be_opened() {
    if std::env::var_os(TELLS).is_some() {
        hub_js::process::raise_open_files();
        let _ = std::io::Write::write_all(
            &mut std::io::stdout(),
            format!("limit:{}\n", limit().trim()).as_bytes(),
        );
        return;
    }
    let own = std::env::current_exe().unwrap();
    let case = [
        "as_many_files_as_node_can_be_opened",
        "--exact",
        "--nocapture",
    ];
    let node = "const {execSync}=require('node:child_process');\
        console.log('limit:'+execSync('ulimit -n',{shell:'/bin/sh'}).toString().trim())";
    for hard in ["1000", "256", "unlimited"] {
        let ours = begun_with(hard, own.to_str().unwrap(), &case);
        let theirs = begun_with(hard, "node", &["-e", node]);
        assert_eq!(ours, theirs, "with {hard}");
        assert!(!ours.is_empty(), "with {hard}");
    }
}
