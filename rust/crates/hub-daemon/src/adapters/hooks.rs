//! Session hooks, chat launchers and the OpenCode plugin (`memory-hooks.ts`, `opencode-chat.ts`,
//! `usage-statusline.ts`). Commands receive the event as JSON on stdin.

use crate::paths::Under;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hub_js::JsValue;

use super::base::{Endpoint, push};
use super::clients::config_path;
use super::manifest::Manifest;
use super::plan::{DriftItem, Plan, Planner};
use super::region::{Region, RegionKind, read_region};
use crate::config::System;
use crate::js::{number, object, text};

const MARK: &str = "--agenthub-memory-hook";
const PLUGIN: &str = include_str!("opencode-plugin.js.in");

fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

/// A single quoted PowerShell literal; the typographic quotes it also takes as delimiters are
/// doubled. Windows PowerShell 5.1 passes neither `"` nor line breaks intact to a native program.
fn powershell_word(value: &str) -> Result<String, String> {
    if value.contains(['"', '\0', '\r', '\n']) {
        return Err(
            "La ruta del hook contiene caracteres que PowerShell no pasa intactos al ejecutable"
                .into(),
        );
    }
    let mut word = String::from("'");
    for character in value.chars() {
        if matches!(
            character,
            '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}'
        ) {
            word.push(character);
        }
        word.push(character);
    }
    word.push('\'');
    Ok(word)
}

/// The script that runs a GUI subsystem executable with the console handles of the hook, as a
/// plain PowerShell call can end before it does.
fn windows_invocation(command: &str, args: &[String], forward: bool) -> Result<String, String> {
    let words: Vec<String> = args
        .iter()
        .map(|arg| powershell_word(arg))
        .collect::<Result<_, _>>()?;
    let forwarded = if forward { " + $args" } else { "" };
    let words = format!("@({}){forwarded}", words.join(", "));
    let quote = r#"{ '"' + (($_ -replace '(\\*)"', '$1$1\"') -replace '(\\+)$', '$1$1') + '"' }"#;
    let redirect = |stream: &str| match forward {
        true => format!("[Console]::Is{stream}Redirected"),
        false => "$true".to_owned(),
    };
    Ok([
        "$ErrorActionPreference='Stop'".to_owned(),
        "$ProgressPreference='SilentlyContinue'".to_owned(),
        "$env:ELECTRON_RUN_AS_NODE='1'".to_owned(),
        format!("$argv = (({words}) | ForEach-Object {quote}) -join ' '"),
        "$start = New-Object System.Diagnostics.ProcessStartInfo".to_owned(),
        format!("$start.FileName = {}", powershell_word(command)?),
        "$start.Arguments = $argv".to_owned(),
        "$start.UseShellExecute = $false".to_owned(),
        "$start.WorkingDirectory = (Get-Location).ProviderPath".to_owned(),
        format!("$start.RedirectStandardInput = {}", redirect("Input")),
        format!("$start.RedirectStandardOutput = {}", redirect("Output")),
        format!("$start.RedirectStandardError = {}", redirect("Error")),
        "$child = [System.Diagnostics.Process]::Start($start)".to_owned(),
        "if ($start.RedirectStandardOutput) { $out = $child.StandardOutput.BaseStream.CopyToAsync([Console]::OpenStandardOutput()) }".to_owned(),
        "if ($start.RedirectStandardError) { $err = $child.StandardError.BaseStream.CopyToAsync([Console]::OpenStandardError()) }".to_owned(),
        "if ($start.RedirectStandardInput) { try { [Console]::OpenStandardInput().CopyTo($child.StandardInput.BaseStream) } catch [System.IO.IOException] {} finally { $child.StandardInput.Close() } }".to_owned(),
        "$child.WaitForExit()".to_owned(),
        "if ($start.RedirectStandardOutput) { $out.Wait() }".to_owned(),
        "if ($start.RedirectStandardError) { $err.Wait() }".to_owned(),
        "exit $child.ExitCode".to_owned(),
    ]
    .join("; "))
}

/// Claude Code and Gemini CLI run hooks with PowerShell on Windows. The shell of Codex there is
/// not documented: `-EncodedCommand` is a token every shell passes as it is.
pub fn hook_command(
    windows: bool,
    command: &str,
    args: &[String],
    encoded: bool,
) -> Result<String, String> {
    if !windows {
        let words: Vec<String> = std::iter::once(command)
            .chain(args.iter().map(String::as_str))
            .map(shell_word)
            .collect();
        return Ok(format!("ELECTRON_RUN_AS_NODE=1 {}", words.join(" ")));
    }
    let script = windows_invocation(command, args, false)?;
    if !encoded {
        return Ok(script);
    }
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Ok(format!(
        "powershell.exe -NoProfile -NonInteractive -OutputFormat Text -ExecutionPolicy Bypass -EncodedCommand {}",
        STANDARD.encode(bytes)
    ))
}

/// The hooks file of Kiro, a whole file of the hub.
fn kiro_file(command: &str) -> String {
    let hook = |name: &str, trigger: &str| {
        object([
            ("name", text(name)),
            ("trigger", text(trigger)),
            (
                "action",
                object([("type", text("command")), ("command", text(command))]),
            ),
        ])
    };
    let file = object([
        ("version", text("v1")),
        (
            "hooks",
            JsValue::Array(vec![
                hook("agenthub-memory-session-start", "SessionStart"),
                hook("agenthub-memory-post-compact", "PostCompact"),
            ]),
        ),
    ]);
    hub_js::pretty(&file) + "\n"
}

/// Whether `source` is the plugin of OpenCode with some values in its markers.
fn is_open_code_plugin(source: &str) -> bool {
    let markers = [
        "\"__COMMAND__\"",
        "\"__ARGS__\"",
        "\"__ENABLED__\"",
        "\"__CHAT__\"",
    ];
    let mut places: Vec<(usize, &str)> = markers
        .iter()
        .flat_map(|marker| {
            PLUGIN
                .match_indices(marker)
                .map(move |(at, _)| (at, *marker))
        })
        .collect();
    places.sort_unstable();
    let (mut rest, mut from) = (source, 0);
    for (index, (at, marker)) in places.iter().enumerate() {
        let Some(after) = rest.strip_prefix(&PLUGIN[from..*at]) else {
            return false;
        };
        from = at + marker.len();
        let next = places.get(index + 1).map_or(PLUGIN.len(), |(at, _)| *at);
        let following = &PLUGIN[from..next];
        // The value ends where the text of the template goes on with something it can read as one.
        let value_end = after
            .match_indices(following)
            .map(|(end, _)| end)
            .find(|end| {
                let value = after
                    .get(..*end)
                    .and_then(|value| hub_js::parse(value).ok());
                value.is_some_and(|value| match *marker {
                    "\"__COMMAND__\"" => matches!(value, JsValue::String(_)),
                    "\"__ARGS__\"" => matches!(&value, JsValue::Array(items)
                    if items.iter().all(|item| matches!(item, JsValue::String(_)))),
                    _ => matches!(value, JsValue::Bool(_)),
                })
            });
        let Some(end) = value_end else {
            return false;
        };
        rest = &after[end..];
    }
    rest == &PLUGIN[from..]
}

/// Whether a hooks file or plugin is exactly one the hub writes, for any gateway.
pub(crate) fn written_by_hub(path: &Path, content: &str) -> bool {
    if path.extension().is_some_and(|extension| extension == "js") {
        return is_open_code_plugin(content);
    }
    let command = hub_js::parse(content).ok().and_then(|file| {
        let JsValue::Array(hooks) = file.get("hooks")? else {
            return None;
        };
        let command = hooks
            .first()?
            .get("action")?
            .get("command")?
            .as_str_units()?;
        Some(command.to_string_lossy())
    });
    command.is_some_and(|command| kiro_file(&command) == content)
}

/// Source of the plugin OpenCode loads; it has no dependencies, the broker lives in the hub.
fn open_code_plugin(command: &str, args: &[String], enabled: bool, chat: bool) -> String {
    let command = hub_js::stringify(&text(command));
    let args = hub_js::stringify(&JsValue::Array(args.iter().map(|a| text(a)).collect()));
    let (enabled, chat) = (enabled.to_string(), chat.to_string());
    let values = [
        ("\"__COMMAND__\"", command.as_str()),
        ("\"__ARGS__\"", args.as_str()),
        ("\"__ENABLED__\"", enabled.as_str()),
        ("\"__CHAT__\"", chat.as_str()),
    ];
    // One pass, so that a value holding a marker is not expanded.
    let mut source = String::new();
    let mut rest = PLUGIN;
    while let Some((at, marker, value)) = values
        .iter()
        .filter_map(|(marker, value)| rest.find(marker).map(|at| (at, marker, value)))
        .min_by_key(|(at, ..)| *at)
    {
        source.push_str(&rest[..at]);
        source.push_str(value);
        rest = &rest[at + marker.len()..];
    }
    source.push_str(rest);
    source
}

fn tool_named(snapshot: &JsValue, names: &[&str]) -> bool {
    let list = |value: Option<&JsValue>| match value {
        Some(JsValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    list(snapshot.get("servers")).iter().any(|server| {
        list(server.get("tools")).iter().any(|tool| {
            tool.get("name")
                .and_then(JsValue::as_str_units)
                .is_some_and(|name| names.contains(&name.to_string_lossy().as_str()))
        })
    })
}

fn cli_kind(snapshot: &JsValue) -> String {
    crate::js::field(snapshot, "cli_kind")
}

/// Arguments of the bridge with its `gateway` word replaced.
fn replaced(endpoint: &Endpoint, word: &str) -> Vec<String> {
    endpoint
        .args
        .iter()
        .map(|arg| match arg.as_str() {
            "gateway" => word.to_owned(),
            _ => arg.clone(),
        })
        .collect()
}

fn blocked(path: &Path, region: &str, reason: String) -> Plan {
    Plan {
        changes: Vec::new(),
        drift: vec![DriftItem::new(path, region, reason)],
    }
}

struct Hooks<'a> {
    planner: Planner<'a>,
    system: &'a System<'a>,
    endpoint: &'a Endpoint,
    args: Vec<String>,
    windows: bool,
    enabled: bool,
    chat: bool,
}

impl Hooks<'_> {
    fn command(&self, extra: &[&str], encoded: bool) -> Result<String, String> {
        let mut args = self.args.clone();
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        hook_command(self.windows, &self.endpoint.command, &args, encoded)
    }

    /// The script that starts a client inside a chat session of the hub.
    fn launcher(&self) -> Plan {
        let path = launcher_path(self.planner.cli_kind, self.planner.home, self.windows);
        let Some(path) = path.filter(|_| self.chat) else {
            return Plan::default();
        };
        let mut args = replaced(self.endpoint, "chat");
        args.push("--".into());
        let content = match self.windows {
            true => match windows_invocation(&self.endpoint.command, &args, true) {
                Ok(script) => format!("\u{feff}{script}\n"),
                Err(reason) => return blocked(&path, "launcher", reason),
            },
            false => {
                let words: Vec<String> = std::iter::once(&self.endpoint.command)
                    .chain(&args)
                    .map(|word| shell_word(word))
                    .collect();
                format!(
                    "#!/bin/sh\nexport ELECTRON_RUN_AS_NODE=1\nexec {} \"$@\"\n",
                    words.join(" ")
                )
            }
        };
        self.planner.file_write(&path, content, 0o700, "")
    }

    /// Named definitions, flat `Stop` handlers and payloads without the event name, so each
    /// command carries it.
    fn antigravity(&self) -> Plan {
        let path = self.planner.home.under(".gemini/config/hooks.json");
        let handler = |event: &str| -> Result<JsValue, String> {
            Ok(object([
                ("type", text("command")),
                (
                    "command",
                    text(&self.command(&["--hook-event", event], true)?),
                ),
                ("timeout", number(if self.windows { 10 } else { 5 })),
            ]))
        };
        let value = (|| -> Result<JsValue, String> {
            if !self.enabled {
                return Ok(object([("enabled", JsValue::Bool(false))]));
            }
            let list = |item: JsValue| JsValue::Array(vec![item]);
            let matched = object([
                ("matcher", text("^mcp_hub_.*")),
                ("hooks", list(handler("PreToolUse")?)),
            ]);
            let mut value = object([
                ("PreToolUse", list(matched)),
                ("Stop", list(handler("Stop")?)),
            ]);
            if self.chat {
                for event in ["SessionStart", "PreInvocation"] {
                    push(&mut value, event, list(handler(event)?));
                }
            }
            Ok(value)
        })();
        match value {
            Ok(value) => self.planner.json_value(
                &path,
                &["agenthub-memory"],
                Some(&value),
                "Eventos de conversación de Antigravity para la memoria",
            ),
            Err(reason) => blocked(&path, "agenthub-memory", reason),
        }
    }

    fn kiro(&self) -> Plan {
        let path = self.planner.home.under(".kiro/hooks/agenthub-memory.json");
        let summary = "Hooks de conversación de Agent Hub para Kiro";
        if !self.chat {
            return self.planner.delete(&path, summary);
        }
        let command = match self.command(&[], false) {
            Ok(command) => command,
            Err(reason) => return blocked(&path, "hooks", reason),
        };
        let content = kiro_file(&command);
        self.planner.file_write(&path, content, 0o600, summary)
    }

    fn open_code(&self) -> Plan {
        let directory = config_path(self.system, "opencode", self.planner.home);
        let path = directory
            .with_file_name("plugins")
            .join("agenthub-memory.js");
        let content = open_code_plugin(&self.endpoint.command, &self.args, self.enabled, self.chat);
        self.planner.file_write(&path, content, 0o600, "")
    }

    /// The hook groups of Claude Code, Codex and Gemini CLI.
    fn events(&self) -> Result<JsValue, String> {
        let kind = self.planner.cli_kind;
        let (codex, claude, gemini) = (
            kind == "codex_cli",
            kind == "claude_code",
            kind == "gemini_cli",
        );
        if !self.enabled {
            return Ok(JsValue::Object(Vec::new()));
        }
        let command = self.command(&[], codex)?;
        let handler = |command: &str, timeout: u64| {
            let mut handler = object([("type", text("command")), ("command", text(command))]);
            if codex && self.windows {
                push(&mut handler, "commandWindows", text(command));
            }
            push(&mut handler, "timeout", number(timeout));
            if claude && self.windows {
                push(&mut handler, "shell", text("powershell"));
            }
            handler
        };
        // Gemini counts milliseconds; PowerShell and the runtime start slower on Windows.
        let timeout = match (gemini, self.windows) {
            (true, true) => 10_000,
            (true, false) => 5000,
            (false, true) => 10,
            (false, false) => 5,
        };
        let group = |handlers: Vec<JsValue>| {
            JsValue::Array(vec![object([("hooks", JsValue::Array(handlers))])])
        };
        let matched = |matcher: &str, handlers: Vec<JsValue>| {
            JsValue::Array(vec![object([
                ("matcher", text(matcher)),
                ("hooks", JsValue::Array(handlers)),
            ])])
        };
        let plain = || handler(&command, timeout);
        // The watcher stays for a week and wakes the session when something arrives.
        let watched = || -> Result<Vec<JsValue>, String> {
            let mut handlers = vec![plain()];
            if self.chat && claude {
                let watch = self.command(&["--hook-event", "Watch"], false)?;
                let mut watcher = handler(&command, 604_800);
                crate::js::set(&mut watcher, "command", text(&watch));
                push(&mut watcher, "asyncRewake", JsValue::Bool(true));
                handlers.push(watcher);
            }
            Ok(handlers)
        };
        let mut events = object([]);
        let before = if gemini { "BeforeTool" } else { "PreToolUse" };
        push(&mut events, before, matched(".*hub.*", vec![plain()]));
        let stop = if gemini { "AfterAgent" } else { "Stop" };
        push(&mut events, stop, group(watched()?));
        if self.chat {
            push(&mut events, "SessionStart", group(watched()?));
            let prompt = if gemini {
                "BeforeAgent"
            } else {
                "UserPromptSubmit"
            };
            push(&mut events, prompt, group(vec![plain()]));
        }
        // Codex limits `SessionEnd` and `Interrupt` to 3 s.
        let end = if codex { 3 } else { timeout };
        push(
            &mut events,
            "SessionEnd",
            group(vec![handler(&command, end)]),
        );
        if codex {
            push(&mut events, "Interrupt", group(vec![handler(&command, 3)]));
        }
        if claude {
            push(&mut events, "StopFailure", group(vec![plain()]));
        }
        // A message received during a long tool call reaches the next request of the model.
        if self.chat && claude {
            for event in ["PostToolUse", "PostToolUseFailure"] {
                push(&mut events, event, matched(".*", vec![plain()]));
            }
            push(&mut events, "PostModelSwitch", group(vec![plain()]));
        }
        Ok(events)
    }

    fn client(&self) -> Plan {
        let home = self.planner.home;
        let path: PathBuf = match self.planner.cli_kind {
            "antigravity" => return self.antigravity(),
            "kiro" => return self.kiro(),
            "opencode" => return self.open_code(),
            "codex_cli" => home.under(".codex/hooks.json"),
            "claude_code" => home.under(".claude/settings.json"),
            "gemini_cli" => home.under(".gemini/settings.json"),
            _ => return Plan::default(),
        };
        match self.events() {
            Ok(events) => self.planner.json_hooks(&path, &["hooks"], &events),
            Err(reason) => blocked(&path, "hooks", reason),
        }
    }
}

/// The files where one client may hold hooks, a plugin or a launcher of the hub.
pub(crate) fn hook_paths(
    system: &System<'_>,
    cli_kind: &str,
    home: &Path,
    windows: bool,
) -> Vec<PathBuf> {
    let mut paths = match cli_kind {
        "claude_code" => vec![home.under(".claude/settings.json")],
        "codex_cli" => vec![home.under(".codex/hooks.json")],
        "gemini_cli" => vec![home.under(".gemini/settings.json")],
        "kiro" => vec![home.under(".kiro/hooks/agenthub-memory.json")],
        "antigravity" => vec![
            home.under(".gemini/config/hooks.json"),
            home.under(".gemini/antigravity-cli/settings.json"),
        ],
        "opencode" => vec![
            config_path(system, "opencode", home)
                .with_file_name("plugins")
                .join("agenthub-memory.js"),
        ],
        _ => Vec::new(),
    };
    paths.extend(launcher_path(cli_kind, home, windows));
    paths
}

fn launcher_path(cli_kind: &str, home: &Path, windows: bool) -> Option<PathBuf> {
    let name = match cli_kind {
        "claude_code" => "claude",
        "opencode" => "opencode",
        "codex_cli" => "codex",
        "gemini_cli" => "gemini",
        "antigravity" => "agy",
        "kiro" => "kiro",
        _ => return None,
    };
    let (directory, suffix) = match windows {
        true => (".agenthub/bin", ".ps1"),
        false => (".local/bin", ""),
    };
    Some(
        home.under(directory)
            .join(format!("agenthub-{name}{suffix}")),
    )
}

/// Plans the hooks and the launcher of the client of a snapshot. `windows` selects the shell the
/// commands are written for.
pub fn plan_memory_hooks(
    system: &System<'_>,
    snapshot: &JsValue,
    endpoint: &Endpoint,
    home: &Path,
    windows: bool,
) -> Plan {
    if !endpoint.is_stdio() || !endpoint.args.iter().any(|arg| arg == "gateway") {
        return Plan::default();
    }
    let mut args = replaced(endpoint, "memory-hook");
    if !args.iter().any(|arg| arg == "--state-dir") {
        return Plan::default();
    }
    args.push(MARK.to_owned());
    let kind = cli_kind(snapshot);
    let manifest = Manifest::load(home);
    let hooks = Hooks {
        planner: Planner {
            home,
            manifest: &manifest,
            cli_kind: &kind,
        },
        system,
        endpoint,
        args,
        windows,
        enabled: tool_named(snapshot, &["finish_notes", "chat_join"]),
        chat: tool_named(snapshot, &["chat_join"]),
    };
    let mut plan = hooks.launcher();
    plan.extend(hooks.client());
    plan
}

/// Claims only an absent or previously managed `statusLine`: a command of the person stays.
pub fn plan_usage_statusline(
    snapshot: &JsValue,
    endpoint: &Endpoint,
    home: &Path,
    windows: bool,
) -> Plan {
    let kind = cli_kind(snapshot);
    let has = |word: &str| endpoint.args.iter().any(|arg| arg == word);
    let supported = matches!(kind.as_str(), "claude_code" | "antigravity");
    if !supported || !endpoint.is_stdio() || !has("gateway") || !has("--state-dir") {
        return Plan::default();
    }
    let antigravity = kind == "antigravity";
    let path = home.under(match antigravity {
        true => ".gemini/antigravity-cli/settings.json",
        false => ".claude/settings.json",
    });
    let manifest = Manifest::load(home);
    let region = Region::new(RegionKind::JsonValue, &["statusLine"], "");
    let enabled = ["chat_join", "usage_status"]
        .iter()
        .all(|name| tool_named(snapshot, &[name]));
    if !enabled && manifest.digest_for(&path, &region).is_none() {
        return Plan::default();
    }
    let args = replaced(endpoint, "usage-statusline");
    let value = match enabled {
        true => match hook_command(windows, &endpoint.command, &args, true) {
            Ok(command) => {
                let mut value = object([("type", text("command")), ("command", text(&command))]);
                if antigravity {
                    push(&mut value, "stack_with_default", JsValue::Bool(true));
                }
                Some(value)
            }
            Err(reason) => return blocked(&path, "statusLine", reason),
        },
        false => None,
    };
    let planner = Planner {
        home,
        manifest: &manifest,
        cli_kind: &kind,
    };
    let plan = planner.json_value(
        &path,
        &["statusLine"],
        value.as_ref(),
        "Lectura nativa de cuotas en statusLine",
    );
    let custom = || {
        read_region(&path, &region)
            .is_ok_and(|found| !matches!(found, None | Some(JsValue::Null | JsValue::Bool(false))))
    };
    // A statusline of the person is valid configuration, not damage.
    if !plan.drift.is_empty() && custom() {
        return Plan::default();
    }
    plan
}
