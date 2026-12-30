//! The draft of an issue about the hub itself, which an agent publishes once the person approves
//! its exact text.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use hub_contracts::error::check;
use hub_contracts::memory::trimmed;
use hub_contracts::schema::{Schema, object, string};
use hub_js::{JsString, JsValue, iso_string, parse_date, stringify};
use regress::Regex;
use serde_json::Value;

use crate::clis::{Cli, Programs};
use crate::context::{Context, Host};
use crate::data::{Data, head, js, new_id};
use crate::error::Result;
use crate::log::{Log, tail};
use crate::redact;
use crate::report::{Problem, build};
use crate::sql::{flag, read, text};

const MAX_WINDOW_MS: i64 = 24 * 60 * 60_000;
const LINES: usize = 200;
/// A draft that was not published goes after this long.
const DRAFT_LIFE: Duration = Duration::from_secs(60 * 60);
const REPOSITORY: &str = "aguara-guazu/agent-hub";
/// The fields of an event that can be public. The other logs never leave the machine.
const PUBLIC_FIELDS: [&str; 29] = [
    "ts",
    "component",
    "event",
    "step",
    "duration_ms",
    "cause",
    "action",
    "state",
    "from",
    "error_code",
    "cli",
    "count",
    "uncertain",
    "session_id",
    "recipient_id",
    "member_id",
    "generation",
    "notice_id",
    "stop_id",
    "boot_id",
    "plan_id",
    "reason",
    "transaction_id",
    "attempt",
    "outcome",
    "drain_boot_id",
    "previous_boot_id",
    "startup_transaction",
    "backup_id",
];

pub(super) static INPUT: LazyLock<Schema> = LazyLock::new(|| {
    let prose = |max| string().trim().min(1).max(max);
    object(vec![
        ("summary", prose(2000)),
        ("steps", string().trim().max(4000).optional()),
        ("expected", string().trim().max(2000).optional()),
        ("observed", prose(4000)),
        ("from", string().datetime(false)),
        ("to", string().datetime(false)),
        ("title", prose(160).optional()),
    ])
    .strict()
});

/// Ids, codes and times: prose, paths and quotes are left out.
fn is_public(value: &str) -> bool {
    let code = |byte: u8| byte.is_ascii_alphanumeric() || b"_:.+-".contains(&byte);
    (1..=100).contains(&value.len()) && value.bytes().all(code)
}

/// The events of the window, with nothing but [`PUBLIC_FIELDS`].
fn events(log: &Log, from: &str, to: &str) -> Vec<String> {
    let mut events = Vec::new();
    for line in tail(log.path(), 20_000) {
        let Ok(event) = hub_js::parse(&line) else {
            continue;
        };
        let time = event.get("ts").and_then(JsValue::as_str_units);
        let time = time.map(JsString::to_string_lossy).unwrap_or_default();
        if time.as_str() < from || time.as_str() > to {
            continue;
        }
        let public = |key: &&str| {
            let value = event.get(key)?;
            let kept = match value {
                JsValue::Number(_) | JsValue::Bool(_) => true,
                JsValue::String(value) => value.to_utf8().is_some_and(|value| is_public(&value)),
                _ => false,
            };
            kept.then(|| (JsString::from(*key), value.clone()))
        };
        let kept = PUBLIC_FIELDS.iter().filter_map(public).collect();
        events.push(stringify(&JsValue::Object(kept)));
    }
    events.split_off(events.len().saturating_sub(LINES))
}

/// What an agent can write between single quotes in any shell.
fn quotable(title: &str, home: &Path) -> String {
    type Pattern = LazyLock<Option<Regex>>;
    static OTHER: Pattern =
        LazyLock::new(|| Regex::with_flags(r"[^\p{L}\p{N} .,:;()#/_+-]", "u").ok());
    static SPACES: Pattern = LazyLock::new(|| Regex::new(r"\s+").ok());
    let mut title = redact::report(title, Some(home));
    for pattern in [&OTHER, &SPACES] {
        let Some(pattern) = pattern.as_ref() else {
            return String::new();
        };
        title = redact::replace(&title, pattern, |_| Some(" ".to_owned()));
    }
    head(trimmed(&title), 160).to_string_lossy()
}

fn platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    }
}

/// The bodies ready to publish, each one in a private file.
pub(super) struct Drafts {
    memory: PathBuf,
    watched: AtomicBool,
}

impl Drafts {
    pub(super) fn new(memory: &Path) -> Self {
        Self {
            memory: memory.to_owned(),
            watched: AtomicBool::new(false),
        }
    }

    /// The folder itself, never what a link points to.
    fn folder(&self, create: bool) -> io::Result<PathBuf> {
        let folder = hub_js::path::realpath_sync(&self.memory)?.join("issue-drafts");
        if create {
            crate::log::private_folder(&folder)?;
        }
        if !fs::symlink_metadata(&folder)?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(folder)
    }

    /// Deletes the ones past their time. Returns how long the next one has.
    fn sweep(&self) -> Option<Duration> {
        let mut next: Option<Duration> = None;
        let entries = self.folder(false).and_then(fs::read_dir);
        for entry in entries.into_iter().flatten().flatten() {
            let name = entry.file_name();
            let draft = name.to_str().and_then(|name| name.strip_suffix(".md"));
            let Ok(info) = entry.metadata() else { continue };
            if !draft.is_some_and(crate::data::is_id) || !info.is_file() {
                continue;
            }
            let written = info.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let age = SystemTime::now().duration_since(written);
            let left = DRAFT_LIFE.saturating_sub(age.unwrap_or_default());
            if left.is_zero() {
                let _ = fs::remove_file(entry.path());
            } else {
                next = Some(next.map_or(left, |next| next.min(left)));
            }
        }
        next
    }

    /// Until there is none left.
    pub(super) async fn watch(&self) {
        if self.watched.swap(true, Ordering::SeqCst) {
            return;
        }
        while let Some(left) = self.sweep() {
            tokio::time::sleep(left).await;
        }
        self.watched.store(false, Ordering::SeqCst);
    }

    /// `None` when the folder is not safe or an agent could not quote its path: the link is left.
    fn write(&self, body: &str) -> Option<String> {
        let folder = self.folder(true).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).ok()?;
        }
        let path = folder.join(format!("{}.md", new_id()));
        let name = path.to_str()?.to_owned();
        if name.contains(['\'', '\0', '\r', '\n', '`', '$', '"']) {
            return None;
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options
            .open(&path)
            .and_then(|mut file| file.write_all(body.as_bytes()));
        written.ok().map(|()| name)
    }
}

/// What happened in the window, as the public body lists it.
async fn history(context: &Context, from: &str, to: &str) -> Result<[Vec<String>; 2]> {
    let window = [from.into(), to.into()];
    read(&context.db, move |sql| {
        let incidents = sql.query(
            &format!(
                "SELECT observed_at,subject_kind,cause,action,member_id,generation FROM \
                 process_incidents WHERE observed_at>=$1 AND observed_at<=$2 ORDER BY \
                 observed_at LIMIT {LINES}"
            ),
            &window,
        )?;
        let notices = sql.query(
            &format!(
                "SELECT created_at,cause,session_id,recipient_id,cancelled_at IS NOT NULL AS \
                 cancelled FROM chat_status_notices WHERE created_at>=$1 AND created_at<=$2 \
                 ORDER BY created_at LIMIT {LINES}"
            ),
            &window,
        )?;
        let incident = |row: &hub_store::Row| {
            let [time, kind, cause, action] =
                ["observed_at", "subject_kind", "cause", "action"].map(|name| text(row, name));
            let or_dash = |name: &str| row.text(name).unwrap_or("-").to_owned();
            let (member, generation) = (or_dash("member_id"), or_dash("generation"));
            format!("{time} {kind} {cause} {action} member={member} generation={generation}")
        };
        let notice = |row: &hub_store::Row| {
            let [time, cause, session, recipient] =
                ["created_at", "cause", "session_id", "recipient_id"].map(|name| text(row, name));
            let end = if flag(row, "cancelled") {
                " cancelled"
            } else {
                ""
            };
            format!("{time} {cause} session={session} recipient={recipient}{end}")
        };
        Ok([
            incidents.iter().map(incident).collect(),
            notices.iter().map(notice).collect(),
        ])
    })
    .await
}

/// Publishes nothing.
pub(super) async fn report(context: &Context, drafts: &Drafts, input: &Value) -> Result<JsValue> {
    let Host {
        version,
        system,
        home,
    } = context.host.as_ref();
    let given = |key: &str| input[key].as_str().filter(|text| !text.is_empty());
    let instant = |key: &str| given(key).and_then(parse_date).unwrap_or_default();
    let (start, end) = (instant("from"), instant("to"));
    let message = "La ventana debe ir de from a to y durar como máximo 24 h.";
    check(start < end && end - start <= MAX_WINDOW_MS, message, 400)?;
    let [from, to] = [start, end].map(|instant| iso_string(instant).unwrap_or_default());
    let [incidents, notices] = history(context, &from, &to).await?;

    let summary = given("summary").unwrap_or_default();
    let first = summary.split('\n').next().unwrap_or_default();
    let title = given("title").map(|title| quotable(title, home));
    let title = title.filter(|title| !title.is_empty()).unwrap_or_else(|| {
        let subject = quotable(&head(first, 120).to_string_lossy(), home);
        let subject = if subject.is_empty() {
            "problema reportado"
        } else {
            &subject
        };
        let title = format!("Agent Hub {version} en {}: {subject}", platform());
        quotable(&title, home)
    });
    let mut environment = vec![("Versión", version.clone()), ("Sistema", system.clone())];
    let programs = Programs::here(home);
    for (cli, name) in Cli::ALL
        .iter()
        .zip(["Claude Code", "Codex CLI", "Kiro CLI"])
    {
        let found = programs.cli(*cli).is_some();
        let state = if found { "instalada" } else { "no instalada" };
        environment.push((name, state.to_owned()));
    }
    environment.push(("Ventana", format!("{from} a {to} (UTC)")));
    let details = [("Pasos", "steps"), ("Esperado", "expected")];
    let detail = |(name, key): (&'static str, &str)| Some((name, given(key)?.to_owned()));
    let problem = Problem {
        title,
        summary: summary.to_owned(),
        error: given("observed").unwrap_or_default().to_owned(),
        environment,
        details: details.into_iter().filter_map(detail).collect(),
        logs: vec![
            ("hub", events(&context.log, &from, &to)),
            ("process_incidents", incidents),
            ("status_notices", notices),
        ],
    };
    let report = build(&problem, home);
    let mut answer = Data::new(Some(&report.json()));
    answer.set("repository", REPOSITORY);
    answer.set("published", false);
    if let Some(file) = drafts.write(&report.text) {
        answer.put("body_file".into(), js(file));
    }
    answer.set(
        "local_logs",
        "core.log and daemon.log stay in the Hub logs folder; attach them only if the person \
         reviews and chooses to.",
    );
    answer.set(
        "guidance",
        "Show the person the exact title and body (text) with times in their local zone. If they \
         edit anything, call this tool again with the edited fields and show the new result. \
         Publish only the last returned title and body_file, after their explicit approval; never \
         add content after it. body_file is private and the Hub deletes it within an hour if it is \
         not published (if the Hub was closed, at its original one-hour expiry after the next \
         start).",
    );
    Ok(answer.into_value())
}
