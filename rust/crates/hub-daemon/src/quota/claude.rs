//! The native `get_usage` of the Claude CLI, without a user prompt nor a transcript read
//! (`usage-quota-claude.ts`).

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hub_js::JsValue;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

use super::QuotaError;
use crate::chat::protocol::{Executable, terminate};
use crate::js::{object, set, text};

const KILL_GRACE: Duration = Duration::from_secs(1);
const OUTPUT_LIMIT: u64 = 1_048_576;
const ARGS: [&str; 11] = [
    "--print",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--strict-mcp-config",
    "--mcp-config",
    "{\"mcpServers\":{}}",
    "--settings",
];

fn failure(reason: &str) -> QuotaError {
    QuotaError(reason.into())
}

async fn send(input: &mut ChildStdin, id: &str, request: JsValue) -> Result<(), QuotaError> {
    let packet = object([
        ("type", text("control_request")),
        ("request_id", text(id)),
        ("request", request),
    ]);
    let line = format!("{}\n", hub_js::stringify(&packet));
    input
        .write_all(line.as_bytes())
        .await
        .map_err(|_| failure("native_usage_unavailable"))
}

/// The `response` of `get_usage` within `limit`. The process is terminated and then killed: it
/// writes its settings and session files, which a kill alone could leave half written.
pub async fn read_claude_usage(
    executable: &Executable,
    cwd: &Path,
    env: &[(String, String)],
    limit: Duration,
) -> Result<JsValue, QuotaError> {
    let mut command = Command::new(&executable.command);
    command
        .args(&executable.prefix)
        .args(ARGS)
        .arg("{\"disableAllHooks\":true}")
        .current_dir(cwd)
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command
        .spawn()
        .map_err(|_| failure("native_usage_unavailable"))?;
    let (Some(mut input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(failure("native_usage_unavailable"));
    };
    let answer = tokio::time::timeout(limit, exchange(&mut input, output))
        .await
        .unwrap_or_else(|_| Err(failure("native_usage_timeout")));
    drop(input);
    terminate(&mut child, KILL_GRACE).await;
    answer
}

async fn exchange(input: &mut ChildStdin, output: ChildStdout) -> Result<JsValue, QuotaError> {
    let initialize = object([("subtype", text("initialize"))]);
    send(input, "init", initialize).await?;
    // One byte over the limit tells an oversized output from one that ended.
    let mut output = output.take(OUTPUT_LIMIT + 1);
    let mut lines = BufReader::new(&mut output).split(b'\n');
    while let Ok(Some(line)) = lines.next_segment().await {
        let packet = hub_js::parse(&String::from_utf8_lossy(&line))
            .map_err(|_| failure("native_usage_invalid"))?;
        let Some(response) = packet.get("response") else {
            continue;
        };
        let is = |value: Option<&JsValue>, expected: &str| value == Some(&text(expected));
        let id = response.get("request_id");
        if !is(packet.get("type"), "control_response") || !(is(id, "init") || is(id, "usage")) {
            continue;
        }
        if !is(response.get("subtype"), "success") {
            return Err(failure("native_usage_unsupported"));
        }
        if is(id, "init") {
            let mut request = object([("subtype", text("get_usage"))]);
            set(&mut request, "skip_behaviors", JsValue::Bool(true));
            send(input, "usage", request).await?;
        } else {
            return Ok(response.get("response").cloned().unwrap_or(JsValue::Null));
        }
    }
    Err(failure(if output.limit() == 0 {
        "native_usage_invalid"
    } else {
        "native_usage_unavailable"
    }))
}
