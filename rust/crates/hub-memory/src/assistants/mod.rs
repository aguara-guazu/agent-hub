//! The resident assistants of the projects.

pub mod agenda;
pub mod attention;
pub mod cases;
pub mod chat;
mod cli_events;
pub mod cli_terminal;
pub mod clock;
pub mod close_shadow;
pub mod context;
pub mod developer;
pub mod inbox;
pub mod jira;
pub mod model;
pub mod module;
pub mod notifications;
pub mod notion;
pub mod notion_reader;
pub mod portfolio;
pub mod ports;
pub mod project_model;
pub mod resident_teams;
pub mod runtime;
pub mod sessions;
pub mod settings;
pub mod signal;
pub mod signals;
pub mod slack;
pub mod teams;
pub mod terminal;
pub mod verify;
pub mod work;

use std::sync::LazyLock;

use icu_normalizer::DecomposingNormalizerBorrowed;
use regress::Regex;

/// Whether what a process left pending has nobody to finish it: no process, this one, or a dead one.
fn abandoned_at_startup(pid: &hub_js::JsValue) -> bool {
    let hub_js::JsValue::Number(pid) = pid else {
        return true;
    };
    let pid = *pid as u32;
    pid == 0 || pid == std::process::id() || !process_exists(pid)
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};
    let pid = i32::try_from(pid).ok().and_then(Pid::from_raw);
    pid.is_some_and(|pid| test_kill_process(pid) != Err(Errno::SRCH))
}

/// When the processes cannot be listed, it is taken as existing.
#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    use std::os::windows::process::CommandExt as _;
    let listing = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(0x0800_0000)
        .output();
    listing.map_or(true, |output| {
        !output.status.success()
            || String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    })
}

/// `String.prototype.trim`.
fn trimmed(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

fn matches_one(pattern: &LazyLock<Option<Regex>>, c: char) -> bool {
    let mut buffer = [0; 4];
    let text = c.encode_utf8(&mut buffer);
    pattern.as_ref().is_some_and(|p| p.find(text).is_some())
}

fn without_marks(decomposed: &str) -> String {
    static MARKS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^\p{M}$", "u").ok());
    decomposed
        .chars()
        .filter(|c| !matches_one(&MARKS, *c))
        .collect()
}

/// The runs of letters and digits, joined by single spaces.
fn spaced(text: &str) -> String {
    static LETTERS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^[\p{L}\p{N}]$", "u").ok());
    text.split(|c| !matches_one(&LETTERS, c))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The lowercase words of a text without accents, joined by single spaces.
fn words(value: &str) -> String {
    let decomposed = DecomposingNormalizerBorrowed::new_nfkd().normalize(value);
    spaced(&without_marks(&decomposed).to_lowercase())
}

/// `value` in canonical decomposition, without accents.
fn unaccented(value: &str) -> String {
    without_marks(&DecomposingNormalizerBorrowed::new_nfd().normalize(value))
}
