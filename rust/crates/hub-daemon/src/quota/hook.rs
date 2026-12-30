//! The quota probe a Codex hook leaves running (`usage-quota-hook.ts`).

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hub_gateway::native_process::{Inspection, inspect_native_process};
use hub_js::JsValue;
use tokio::io::AsyncWriteExt;

use super::installed::within;
use super::{
    QuotaError, collect_protocol_quota, quota_profile_key, quota_profile_ref, with_quota_lease,
};
use crate::chat::client::{NativeChatClient, Transport};
use crate::chat::protocol::{ChatProtocol, Format, Launch, chat_executable};
use crate::js::field;
use crate::state::DaemonState;

const ACCOUNT_FLAGS: [&str; 7] = [
    "--profile",
    "-p",
    "--config",
    "-c",
    "--remote",
    "--oss",
    "--local-provider",
];
const CONFIG_FILE_FLAG: &str = "--config-file";

fn quoted(text: &str) -> usize {
    usize::from(text.starts_with(['"', '\'']))
}

/// The text after one `-c model_reasoning_effort=...` at the start of `text`.
fn effort_override(text: &str) -> Option<&str> {
    let rest = text
        .strip_prefix("--config")
        .or_else(|| text.strip_prefix("-c"))?;
    let spaced = rest.trim_start();
    if spaced.len() == rest.len() {
        return None;
    }
    let rest = &spaced[quoted(spaced)..];
    let rest = rest.strip_prefix("model_reasoning_effort=")?;
    let rest = &rest[quoted(rest)..];
    let rest = ["low", "medium", "high", "xhigh", "max"]
        .iter()
        .find_map(|level| rest.strip_prefix(level))?;
    let rest = &rest[quoted(rest)..];
    Some(&rest[quoted(rest)..])
}

/// A hook does not expose argv: a command with account or routing overrides is refused.
pub fn quota_hook_profile_safe(command: &str) -> bool {
    let mut remaining = String::new();
    let mut text = command;
    while let Some(first) = text.chars().next() {
        match effort_override(text) {
            Some(rest) => text = rest,
            None => {
                remaining.push(first);
                text = &text[first.len_utf8()..];
            }
        }
    }
    let starts = std::iter::once(0).chain(
        remaining
            .char_indices()
            .filter(|(_, c)| c.is_whitespace())
            .map(|(at, c)| at + c.len_utf8()),
    );
    !starts.into_iter().any(|at| {
        let word = &remaining[at..];
        let word = word.strip_prefix(['"', '\'']).unwrap_or(word);
        ACCOUNT_FLAGS
            .iter()
            .chain(std::iter::once(&CONFIG_FILE_FLAG))
            .any(|flag| {
                word.strip_prefix(flag).is_some_and(|rest| {
                    rest.chars()
                        .next()
                        .is_none_or(|c| c.is_whitespace() || "=\"'".contains(c))
                })
            })
    })
}

/// Whether the command line runs the `codex` binary before any `-c` argument.
fn runs_codex(command: &str) -> bool {
    let invocation = command
        .match_indices("-c")
        .find(|(at, _)| {
            command[..*at].ends_with(char::is_whitespace)
                && command[at + 2..].starts_with(char::is_whitespace)
        })
        .map_or(command, |(at, _)| command[..at].trim_end());
    invocation.match_indices("codex").any(|(at, name)| {
        let before = invocation[..at].chars().next_back();
        let rest = &invocation[at + name.len()..];
        let rest = rest.strip_prefix(".exe").unwrap_or(rest);
        matches!(before, None | Some('/' | '\\'))
            && rest.chars().next().is_none_or(char::is_whitespace)
    })
}

fn daemonless(command: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    command.match_indices("app-server").all(|(at, name)| {
        command[..at].chars().next_back().is_some_and(word)
            || command[at + name.len()..].chars().next().is_some_and(word)
    })
}

/// Leaves `program args...` running detached with the payload of the probe on its input.
pub async fn launch_quota_hook_probe(program: &Path, args: &[String], payload: &JsValue) {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .env("ELECTRON_RUN_AS_NODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000 | 0x0000_0008);
    let Ok(mut child) = command.spawn() else {
        return;
    };
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(hub_js::stringify(payload).as_bytes()).await;
    }
}

pub struct HookProbe<'a> {
    pub env: &'a (dyn Fn(&str) -> Option<String> + Send + Sync),
    pub home: &'a Path,
    pub runtime: &'a Path,
}

impl HookProbe<'_> {
    fn search_path(&self) -> String {
        let mut directories = vec![(self.env)("PATH").unwrap_or_default()];
        directories.push(self.home.join(".local/bin").to_string_lossy().into_owned());
        if cfg!(windows) {
            directories.extend(
                (self.env)("APPDATA")
                    .map(|data| Path::new(&data).join("npm").to_string_lossy().into_owned()),
            );
        } else {
            directories.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
        }
        directories.retain(|directory| !directory.is_empty());
        directories.join(if cfg!(windows) { ";" } else { ":" })
    }

    /// Probes the account of the Codex session named by `raw`, while its process is the one that
    /// ran the hook. The session is already registered: none is joined.
    pub async fn run(
        &self,
        state: &DaemonState,
        agent_id: &str,
        raw: &JsValue,
    ) -> Result<(), QuotaError> {
        let string = |key: &str| {
            raw.get(key)
                .and_then(JsValue::as_str_units)
                .map(|found| found.to_string_lossy())
        };
        let (Some(native), Some(cwd), Some(started)) = (
            string("native_id"),
            string("cwd"),
            string("process_started"),
        ) else {
            return Ok(());
        };
        let pid = match raw.get("process_id") {
            Some(JsValue::Number(pid)) if pid.fract() == 0.0 && *pid > 1.0 => *pid as u32,
            _ => return Ok(()),
        };
        if native.is_empty()
            || native.encode_utf16().count() > 512
            || !Path::new(&cwd).is_absolute()
        {
            return Ok(());
        }
        let Inspection::Running(owner) = inspect_native_process(pid).await else {
            return Ok(());
        };
        if owner.started != started
            || !runs_codex(&owner.command)
            || !daemonless(&owner.command)
            || !quota_hook_profile_safe(&owner.command)
        {
            return Ok(());
        }
        let cli = state
            .load_snapshot(agent_id)
            .map(|snapshot| field(&snapshot, "cli_kind"));
        if cli.as_deref() != Some("codex_cli") {
            return Ok(());
        }
        let orca = (self.env)("ORCA_WORKTREE_ID");
        let broker = NativeChatClient::new(
            state,
            agent_id,
            &native,
            &cwd,
            Transport::TuiPrompt,
            orca.as_deref(),
        )?;
        if !broker.usage_enabled() {
            return Ok(());
        }
        let search = self.search_path();
        let executable = chat_executable("codex", &search, self.runtime, cfg!(windows));
        let mut env = vec![("PATH".to_owned(), search)];
        if !executable.prefix.is_empty() {
            env.push(("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned()));
        }
        let lookup = |wanted: &str| {
            env.iter()
                .find(|(name, _)| name == wanted)
                .map(|(_, value)| value.clone())
                .or_else(|| (self.env)(wanted))
        };
        let folder = Some(Path::new(&cwd));
        let key = quota_profile_key("codex_cli", &executable.command, &lookup, folder);
        with_quota_lease(state.root(), &key, || async {
            if !broker.usage_enabled() {
                return Ok(());
            }
            let mut args = executable.prefix.clone();
            args.push("app-server".into());
            let launch = Launch {
                command: &executable.command,
                args: &args,
                cwd: Path::new(&cwd),
                env: &env,
            };
            let mut protocol =
                ChatProtocol::spawn(Format::Codex, &launch).map_err(|error| QuotaError(error.0))?;
            let profile = quota_profile_ref("codex_cli", &executable.command, &lookup, folder);
            let sample =
                collect_protocol_quota(&mut protocol, "codex_cli", &broker, Some(&profile));
            let outcome = within(Duration::from_secs(25), sample).await;
            protocol.close().await;
            outcome
        })
        .await?;
        Ok(())
    }
}
