//! The quota telemetry against the modules of 1.0.x, with synthetic clients, hub and provider.
#![allow(clippy::unwrap_used)]

#[path = "../../hub-memory/tests/common/files.rs"]
mod files;
#[path = "../../hub-memory/tests/common/stand_in.rs"]
mod stand_in;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use hub_daemon::quota::adapters::{
    antigravity_quotas, claude_control_quotas, claude_quotas, codex_account_id, codex_quotas,
    google_quotas, kiro_quotas, kiro_rate_limit, opaque_quota_account, opencode_quotas,
};
use hub_daemon::quota::hook::{HookProbe, quota_hook_profile_safe};
use hub_daemon::quota::http::{HttpQuota, Origins};
use hub_daemon::quota::installed::Probe;
use hub_daemon::quota::statusline::Statusline;
use hub_daemon::quota::{
    quota_probe_compatible_args, quota_profile_key, quota_profile_ref, with_quota_lease,
};
use hub_daemon::state::DaemonState;
use hub_gateway::native_process::{Inspection, inspect_native_process};
use hub_js::JsValue;
use serde_json::{Value, json};

const NOW: i64 = 1_800_000_000_000;

fn manifest() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn write(path: PathBuf, content: &str) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    path
}

#[cfg(unix)]
fn executable(path: PathBuf, content: &str) -> PathBuf {
    let path = write(path, content);
    files::permit(&path, 0o755);
    path
}

fn reference() -> Command {
    let mut command = Command::new(stand_in::found("node"));
    command
        .arg(manifest().join("tests/fixtures/quota-reference.mjs"))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"));
    command
}

fn scratch(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("hub-quota-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    hub_js::path::realpath_sync(&base).unwrap()
}

fn js(value: &Value) -> JsValue {
    hub_js::parse(&value.to_string()).unwrap()
}

fn plain(value: &JsValue) -> Value {
    serde_json::from_str(&hub_js::stringify(value)).unwrap()
}

fn list(values: Vec<JsValue>) -> Value {
    Value::Array(values.iter().map(plain).collect())
}

fn cases(root: &Path) -> Vec<Value> {
    let later = 1_900_000_000;
    let window = |used: Value, reset: Value| json!({"usedPercent": used, "resetsAt": reset, "windowDurationMins": 300});
    let codex = [
        json!({"rateLimits": {"limitId": "codex", "primary": window(json!(12.5), json!(later)), "secondary": null}}),
        json!({"rateLimits": {"limitId": "codex", "primary": null, "secondary": null}}),
        json!({"rateLimits": {"limitId": "codex", "primary": window(json!(101), json!(later))}}),
        json!({"rateLimits": {"limitId": "codex", "primary": window(json!(5), json!(100)), "secondary": null}}),
        json!({"rateLimits": {"limitId": "codex", "primary": {"usedPercent": 1}, "secondary": null}, "ordinaryUsageAllowed": false}),
        json!({"rateLimitsByLimitId": {
            "codex": {"limitId": "codex", "primary": window(json!(0), json!(later)), "secondary": window(json!(100), json!(later)), "rateLimitReachedType": "x"},
            "other": {"limitId": "other", "primary": window(json!(3), json!(later)), "secondary": null, "spendControlReached": true},
            "bad": {"primary": null}
        }}),
        json!({}),
    ];
    let status =
        |five: Value, seven: Value| json!({"rate_limits": {"five_hour": five, "seven_day": seven}});
    let valid = json!({"used_percentage": 23.5, "resets_at": later});
    let claude = [
        status(valid.clone(), valid.clone()),
        status(valid.clone(), Value::Null),
        status(
            json!({"used_percentage": 4, "resets_at": 100}),
            valid.clone(),
        ),
        json!({"rate_limits": {"five_hour": valid, "seven_day": valid, "spend_limit": valid}}),
        json!({"rate_limits": {"five_hour": valid, "seven_day": valid, "spend_limit": null}}),
        json!({}),
    ];
    let stamp = "2099-01-01T00:00:00Z";
    let used = |value: i64| json!({"utilization": value, "resets_at": stamp});
    let control = [
        json!({"rate_limits_available": false}),
        json!({"rate_limits_available": true, "rate_limits": {
            "five_hour": used(1), "seven_day": used(2), "seven_day_opus": used(3), "seven_day_sonnet": null,
            "model_scoped": [{"display_name": "Fable 5 (1M)", "utilization": 4, "resets_at": stamp}, {"display_name": 1}],
            "limits": [{"kind": "session"}, {"kind": "weekly_all", "percent": 6, "resets_at": stamp}, {"kind": "weekly_scoped", "percent": 9, "resets_at": stamp, "scope": {"model": {"display_name": "Fable 5 (1M)"}}},
                {"kind": "surface", "percent": 8, "scope": {"surface": {"display_name": "Cowork"}}}, {"kind": "extra", "percent": 7, "resets_at": "no"}]
        }}),
        json!({"rate_limits_available": true}),
    ];
    let row = |kind: &str, used: i64| json!({"resourceType": kind, "hasLimit": true, "used": used, "limit": 100});
    let kiro_data = |rows: Value, overage: bool| json!({"success": true, "data": {"usageBreakdowns": rows, "overagesEnabled": overage, "bonusCredits": [], "addOnCredits": [], "billingCycleReset": "2099-02-01"}});
    let kiro = [
        kiro_data(json!([row("CREDIT", 30)]), false),
        kiro_data(json!([row("CREDIT", 130)]), false),
        kiro_data(json!([row("CREDIT", 30)]), true),
        kiro_data(json!([row("OTHER", 30)]), false),
        kiro_data(json!([row("CREDIT", 1), row("CREDIT", 2)]), false),
        json!({"success": false}),
    ];
    let bucket = |model: &str, fraction: Value, reset: &str, kind: &str| json!({"modelId": model, "remainingFraction": fraction, "resetTime": reset, "tokenType": kind});
    let google = [
        json!({"buckets": [bucket("g-1", json!(1), stamp, "REQUESTS"), bucket("g-1", json!(0.1), stamp, "REQUESTS"),
            bucket("g-2", json!(2), stamp, "x"), bucket("g-3", json!(0.5), "2000-01-01T00:00:00Z", "bad type"), bucket("-bad", json!(0.5), stamp, "x")]}),
        json!({"buckets": []}),
        json!({"buckets": [{"modelId": 1}]}),
    ];
    let go_row = |percent: i64| json!({"percent": percent, "resetsAt": stamp});
    let opencode = [
        json!({"usage": {"rolling": go_row(1), "weekly": go_row(2), "monthly": go_row(3)}}),
        json!({"usage": {"rolling": go_row(101)}}),
    ];
    let mut cases = Vec::new();
    for raw in codex {
        cases.push(json!(["codex", [raw, "acc", NOW]]));
    }
    for raw in claude {
        cases.push(json!(["claude", [raw, NOW]]));
    }
    for raw in control {
        cases.push(json!(["control", [raw, NOW]]));
    }
    for raw in kiro {
        cases.push(json!(["kiro", [raw, NOW]]));
    }
    cases.push(json!(["rate", [NOW]]));
    for raw in google {
        cases.push(json!(["google", [raw, "gemini_cli", NOW]]));
    }
    cases.push(json!(["antigravity", [{"quota": {"m": {"remaining_fraction": 0.3, "reset_time": stamp}, "n": {}}}, NOW]]));
    for raw in opencode {
        cases.push(json!(["opencode", [raw, NOW]]));
    }
    for raw in [
        json!({"workspaceRouting": {"chatgptAccountId": "a"}}),
        json!({"workspaceRouting": {"chatgptAccountId": ""}}),
        json!([]),
    ] {
        cases.push(json!(["account", [raw]]));
    }
    cases.push(json!(["opaque", ["openai", "ñ-1"]]));
    for (cli, args) in [
        (
            "codex_cli",
            json!(["-m", "x", "-c", "model_reasoning_effort=\"high\""]),
        ),
        (
            "codex_cli",
            json!(["--model=x", "--config", "model_reasoning_effort=low"]),
        ),
        ("codex_cli", json!(["-c", "model_reasoning_effort=huge"])),
        ("codex_cli", json!(["--profile", "x"])),
        ("codex_cli", json!(["-m", "-x"])),
        ("kiro", json!(["--effort", "high", "--agent=a"])),
        ("kiro", json!(["-m", "x"])),
    ] {
        cases.push(json!(["compatible", [cli, args]]));
    }
    for command in [
        "codex",
        "codex -c model_reasoning_effort=\"high\"",
        "codex --config 'model_reasoning_effort=max' resume",
        "codex -c model=\"x\"",
        "codex --profile a",
        "codex -p=1",
        "codex \"--oss\"",
        "codex --remote",
        "codex --local-provider x",
        "codex --config-file f",
        "codex --profiles",
        "codex --search -c model_reasoning_effort=low -c foo=1",
    ] {
        cases.push(json!(["safe", [command]]));
    }
    let project = root.join("project");
    write(project.join(".codex/config.toml"), "");
    write(project.join("deep/.claude/settings.local.json"), "");
    let cwd = project.join("deep");
    for (cli, cwd) in [
        ("codex_cli", Some(&cwd)),
        ("claude_code", Some(&cwd)),
        ("kiro", Some(&cwd)),
        ("codex_cli", None),
    ] {
        let env = json!({"HOME": "/synthetic", "KIRO_CONFIG_DIR": "k"});
        cases.push(json!(["profile", [cli, "/bin/x", env, cwd]]));
    }
    cases
}

#[test]
fn the_adapters_as_in_1_0_x() {
    let root = scratch("pure");
    let cases = cases(&root);
    let mut child = reference()
        .arg("pure")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = Value::Array(cases.clone()).to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let expected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(expected.len(), cases.len());

    for (case, expected) in cases.iter().zip(expected) {
        let name = case[0].as_str().unwrap();
        let args = &case[1];
        let now = |at: usize| args[at].as_i64().unwrap();
        let text = |at: usize| args[at].as_str().unwrap();
        let found = match name {
            "codex" => list(codex_quotas(&js(&args[0]), Some(text(1)), now(2))),
            "claude" => list(vec![claude_quotas(&js(&args[0]), now(1))]),
            "control" => list(claude_control_quotas(&js(&args[0]), now(1))),
            "kiro" => list(vec![kiro_quotas(&js(&args[0]), now(1))]),
            "rate" => plain(&kiro_rate_limit(now(0))),
            "google" => list(google_quotas(&js(&args[0]), text(1), now(2))),
            "antigravity" => list(antigravity_quotas(&js(&args[0]), now(1))),
            "opencode" => list(vec![opencode_quotas(&js(&args[0]), now(1))]),
            "account" => codex_account_id(&js(&args[0])).map_or(Value::Null, Value::String),
            "opaque" => Value::String(opaque_quota_account(text(0), text(1))),
            "compatible" => {
                let flags: Vec<String> = serde_json::from_value(args[1].clone()).unwrap();
                Value::Bool(quota_probe_compatible_args(text(0), &flags))
            }
            "safe" => Value::Bool(quota_hook_profile_safe(text(0))),
            _ => {
                let env = |name: &str| args[2][name].as_str().map(str::to_owned);
                let cwd = args[3].as_str().map(Path::new);
                json!([
                    quota_profile_ref(text(0), text(1), &env, cwd),
                    quota_profile_key(text(0), text(1), &env, cwd),
                ])
            }
        };
        assert_eq!(found, expected, "{case}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

struct Hub {
    server: Child,
    origin: String,
}

impl Hub {
    fn start() -> Self {
        let mut server = reference()
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut origin = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut origin)
            .unwrap();
        Self {
            server,
            origin: origin.trim().to_owned(),
        }
    }

    /// The requests since the last call, without the instants of each run.
    async fn log(&self) -> Value {
        let url = format!("{}/__log", self.origin);
        let body = reqwest::get(url).await.unwrap().bytes().await.unwrap();
        let mut log: Value = serde_json::from_slice(&body).unwrap();
        timeless(&mut log);
        log
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        drop(self.server.stdin.take());
        let _ = self.server.wait();
    }
}

fn timeless(value: &mut Value) {
    match value {
        Value::Object(entries) => {
            for (key, value) in entries {
                if [
                    "observed_at",
                    "expires_at",
                    "sample_started_at",
                    "session_key",
                ]
                .contains(&key.as_str())
                {
                    *value = json!("-");
                } else {
                    timeless(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(timeless),
        _ => {}
    }
}

/// A client that answers the metadata requests of its protocol.
/// It gets its name first.
const FAKE_CLIENT: &str = r#"
const lines = require("readline").createInterface({ input: process.stdin })
const send = (value) => process.stdout.write(JSON.stringify(value) + "\n")
const reset = 4000000000
const name = process.argv[2]
let ready = false, reads = 0
lines.on("line", (line) => {
  const packet = JSON.parse(line)
  if (packet.type === "control_request") {
    const usage = { rate_limits_available: true, rate_limits: { five_hour: { utilization: 11, resets_at: "2099-01-01T00:00:00Z" } } }
    return send({ type: "control_response", response: { request_id: packet.request_id, subtype: "success", response: packet.request.subtype === "get_usage" ? usage : {} } })
  }
  if (packet.method === "initialized") return void (ready = true)
  if (packet.id === undefined) return
  const greeted = name === "kiro-cli" ? packet.params.protocolVersion === 1 : ready
  if (packet.method === "initialize") {
    if ((name === "kiro-cli") !== (packet.params.protocolVersion === 1)) return
  } else if (!greeted && name === "codex") return
  if (packet.method === "account/read") reads += 1
  const results = {
    initialize: {},
    "account/read": { workspaceRouting: { chatgptAccountId: process.cwd().endsWith("switched") && reads > 1 ? "other-account" : "synthetic-account" } },
    "account/rateLimits/read": { rateLimits: { limitId: "codex", primary: { usedPercent: 7, resetsAt: reset }, secondary: null } },
    "_kiro/account/getUsage": { success: true, data: { usageBreakdowns: [{ resourceType: "CREDIT", hasLimit: true, used: 1, limit: 9 }], overagesEnabled: false, bonusCredits: [], addOnCredits: [] } },
  }
  send({ id: packet.id, result: results[packet.method] })
})
"#;

struct Stage {
    root: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    hub: Hub,
}

const CLIENTS: [(&str, &str); 3] = [
    ("codex_cli", "codex"),
    ("claude_code", "claude"),
    ("kiro", "kiro-cli"),
];

impl Stage {
    fn new(name: &str) -> Self {
        let root = scratch(name);
        let (home, bin) = (root.join("home"), root.join("bin"));
        // Every client the probes look for is a fake that comes first in PATH.
        let client = write(root.join("client.cjs"), FAKE_CLIENT);
        std::fs::create_dir_all(&bin).unwrap();
        for (_, command) in CLIENTS {
            stand_in::stand_in(&bin, command, &client);
        }
        write(
            home.join(".local/share/opencode/auth.json"),
            r#"{"opencode-go": {"type": "api", "key": "synthetic-key"}}"#,
        );
        Self {
            hub: Hub::start(),
            root,
            home,
            bin,
        }
    }

    fn state(&self, name: &str, cli: &str) -> PathBuf {
        let state = self.root.join(name);
        write(
            state.join("credentials.json"),
            &json!({"control_plane_url": self.hub.origin, "machine_id": "m", "token": "machine-token"})
                .to_string(),
        );
        write(
            state.join("snapshots/agent.json"),
            &json!({"cli_kind": cli, "servers": [{"tools": [{"name": "usage_status"}, {"name": "chat_join"}]}]})
                .to_string(),
        );
        state
    }

    fn drive(&self, mode: &str, state: &Path, extra: &str) -> Vec<u8> {
        self.drive_from(&self.home, mode, state, extra)
    }

    fn drive_from(&self, home: &Path, mode: &str, state: &Path, extra: &str) -> Vec<u8> {
        let output = reference()
            .args(["drive", mode, &self.hub.origin])
            .arg(state)
            .args(["agent", extra])
            .env_clear()
            .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
            .envs(stand_in::of_the_system(home, &std::env::temp_dir()))
            // `ps` identifies the session of the hook and writes its start time in local time.
            .env("PATH", stand_in::search_path(&self.bin))
            .envs(std::env::var_os("TZ").map(|zone| ("TZ", zone)))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn env(&self) -> impl Fn(&str) -> Option<String> + Send + Sync + use<> {
        let (home, bin) = (self.home.clone(), self.bin.clone());
        move |name: &str| match name {
            "HOME" => Some(home.to_string_lossy().into_owned()),
            "USERPROFILE" if cfg!(windows) => Some(home.to_string_lossy().into_owned()),
            "PATH" => Some(bin.to_string_lossy().into_owned()),
            _ => None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_installed_probes_as_in_1_0_x() {
    let stage = Stage::new("installed");
    let env = stage.env();
    let origins = Origins {
        opencode: stage.hub.origin.clone(),
        ..Origins::default()
    };
    let probe = Probe {
        home: &stage.home,
        env: &env,
        runtime: Path::new("/nonexistent"),
        origins: &origins,
    };
    for (cli, _) in CLIENTS {
        let before = stage.state(&format!("{cli}-reference"), cli);
        stage.drive("installed", &before, "");
        let expected = stage.hub.log().await;
        assert!(expected.as_array().unwrap().len() >= 2, "{cli}: {expected}");

        let state = DaemonState::new(stage.state(cli, cli));
        probe.collect(&state, "agent").await.unwrap();
        assert_eq!(stage.hub.log().await, expected, "{cli}");
        // The lease holds the next probe.
        probe.collect(&state, "agent").await.unwrap();
        assert_eq!(stage.hub.log().await, json!([]), "{cli}");
    }
    // The account changes while its limits are read.
    let switched = stage.root.join("switched");
    std::fs::create_dir_all(&switched).unwrap();
    let before = stage.state("switched-reference", "codex_cli");
    stage.drive_from(&switched, "installed", &before, "");
    let expected = stage.hub.log().await;
    let other = |name: &str| match name {
        "HOME" => Some(switched.to_string_lossy().into_owned()),
        "USERPROFILE" if cfg!(windows) => Some(switched.to_string_lossy().into_owned()),
        name => env(name),
    };
    let state = DaemonState::new(stage.state("switched-state", "codex_cli"));
    Probe {
        home: &switched,
        env: &other,
        ..probe
    }
    .collect(&state, "agent")
    .await
    .unwrap();
    let log = stage.hub.log().await;
    assert_eq!(log.as_array().unwrap().len(), 2, "{log}");
    assert_eq!(log, expected);
    // The provider of 1.0.x is fixed, so only its effect on the hub is known here.
    let state = DaemonState::new(stage.state("opencode", "opencode"));
    probe.collect(&state, "agent").await.unwrap();
    let log = stage.hub.log().await;
    let urls: Vec<_> = log
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| &entry["url"])
        .collect();
    assert_eq!(
        urls,
        [
            "/zen/go/v1/usage",
            "/api/memory/usage/installed",
            "/api/memory/usage/installed"
        ]
    );
    std::fs::remove_dir_all(&stage.root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_http_quotas_as_in_1_0_x() {
    let stage = Stage::new("http");
    let manifest = stage
        .root
        .join("lib/node_modules/@google/gemini-cli/package.json");
    write(manifest.clone(), r#"{"name": "@google/gemini-cli"}"#);
    let core = manifest
        .parent()
        .unwrap()
        .join("node_modules/@google/gemini-cli-core");
    write(
        core.join("package.json"),
        r#"{"name": "@google/gemini-cli-core", "main": "dist/index.js"}"#,
    );
    write(core.join("dist/index.js"), "");
    write(
        core.join("dist/code_assist/oauth2.js"),
        "const OAUTH_CLIENT_ID = 'synthetic-id';\nconst OAUTH_CLIENT_SECRET = \"synthetic value\";\n",
    );
    let origins = Origins {
        opencode: stage.hub.origin.clone(),
        google_token: stage.hub.origin.clone(),
        google_code: stage.hub.origin.clone(),
    };
    let env = stage.env();
    let source = HttpQuota {
        home: &stage.home,
        env: &env,
        origins: &origins,
    };
    let credentials = stage.home.join(".gemini/oauth_creds.json");
    let fresh = json!({"access_token": "current", "expiry_date": 4_000_000_000_000_i64});
    let expired =
        json!({"access_token": "old", "expiry_date": 1, "refresh_token": "synthetic-refresh"});
    let auth = stage.home.join(".local/share/opencode/auth.json");
    for content in [
        r#"{"other": {"type": "api", "key": "synthetic-key"}}"#,
        "{}",
    ] {
        write(auth.clone(), content);
        let mut expected: Value =
            serde_json::from_slice(&stage.drive("http", &stage.root, "opencode")).unwrap();
        timeless(&mut expected);
        let mut found = list(source.read("opencode").await);
        timeless(&mut found);
        assert_eq!(found, expected, "{content}");
    }
    write(
        auth,
        r#"{"opencode-go": {"type": "api", "key": "synthetic-key"}}"#,
    );
    for (cli, content) in [
        ("opencode", None),
        ("gemini_cli", None),
        ("gemini_cli", Some(fresh)),
        ("gemini_cli", Some(expired)),
        ("gemini_cli", Some(json!({"access_token": "old"}))),
    ] {
        match &content {
            Some(content) => {
                write(credentials.clone(), &content.to_string());
            }
            None => {
                let _ = std::fs::remove_file(&credentials);
            }
        }
        let mut expected: Value =
            serde_json::from_slice(&stage.drive("http", &stage.root, cli)).unwrap();
        timeless(&mut expected);
        let requests = stage.hub.log().await;
        let mut found = list(source.read(cli).await);
        timeless(&mut found);
        assert_eq!(found, expected, "{cli} {content:?}");
        assert_eq!(stage.hub.log().await, requests, "{cli} {content:?}");
    }
    std::fs::remove_dir_all(&stage.root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_statusline_as_in_1_0_x() {
    let stage = Stage::new("statusline");
    let cwd = stage.home.to_string_lossy().into_owned();
    let limits = json!({"five_hour": {"used_percentage": 23.5, "resets_at": 4_000_000_000_i64}});
    let claude = json!({"session_id": "s", "cwd": cwd, "rate_limits": limits, "cost": {"total_api_duration_ms": 1}});
    let mut newer = claude.clone();
    newer["cost"]["total_api_duration_ms"] = json!(2);
    let antigravity = json!({"workspace": {"current_dir": cwd}, "quota": {"m": {"remaining_fraction": 0.5, "reset_time": "2099-01-01T00:00:00Z"}}});
    let mut no_session = claude.clone();
    no_session["session_id"] = Value::Null;
    no_session["conversation_id"] = json!("c");
    let mut no_cwd = claude.clone();
    no_cwd["cwd"] = Value::Null;
    no_cwd["workspace"] = json!({"current_dir": cwd});
    let env = stage.env();
    let statusline = Statusline {
        env: &env,
        runtime: Path::new("/nonexistent"),
    };
    for (cli, inputs) in [
        (
            "claude_code",
            json!([claude, claude, newer, {"session_id": "s"}, {"session_id": "t", "cwd": cwd}, no_session, no_cwd]),
        ),
        ("antigravity", json!([antigravity])),
        ("codex_cli", json!([claude])),
    ] {
        let before = stage.state(&format!("{cli}-reference"), cli);
        let lines: Value =
            serde_json::from_slice(&stage.drive("statusline", &before, &inputs.to_string()))
                .unwrap();
        let expected = stage.hub.log().await;
        let state = DaemonState::new(stage.state(cli, cli));
        let mut found = Vec::new();
        for input in inputs.as_array().unwrap() {
            let _ = std::fs::remove_dir_all(state.root().join("usage-probes"));
            found.push(
                statusline
                    .report(&state, "agent", &js(input))
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(json!(found), lines, "{cli}");
        assert_eq!(stage.hub.log().await, expected, "{cli}");
    }
    std::fs::remove_dir_all(&stage.root).unwrap();
}

/// The program running, and its process.
#[cfg(unix)]
fn session(program: &Path, args: &[&str]) -> (Child, u32) {
    let session = Command::new(program).args(args).spawn().unwrap();
    let id = session.id();
    (session, id)
}

/// `Command` puts the program between quotes; whoever starts a client there does not.
#[cfg(windows)]
fn session(program: &Path, args: &[&str]) -> (Child, u32) {
    const STARTS: &str = "const [program, ...args] = process.argv.slice(1)\n\
        const started = require('child_process').spawn(program, args, { stdio: 'ignore' })\n\
        console.log(started.pid)";
    let mut session = Command::new("node")
        .args(["-e", STARTS, "--"])
        .arg(program)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut told = String::new();
    let output = session.stdout.as_mut().unwrap();
    BufReader::new(output).read_line(&mut told).unwrap();
    (session, told.trim().parse().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hook_probe_as_in_1_0_x() {
    let stage = Stage::new("hook");
    // The session of a client, told apart by its command line.
    let owner = |name: &str, args: &[&str]| {
        let program = stage.root.join(name).join("codex");
        #[cfg(unix)]
        let program = executable(program, "#!/bin/sh\nsleep 30\nexit\n");
        #[cfg(windows)]
        let program = {
            let waits = write(program.with_extension("cjs"), "setTimeout(() => {}, 30000)");
            stand_in::runs(&program, &[waits.to_str().unwrap()])
        };
        session(&program, args)
    };
    let env = stage.env();
    let probe = HookProbe {
        env: &env,
        home: &stage.home,
        runtime: Path::new("/nonexistent"),
    };
    for (name, args, probed) in [
        ("plain", &[][..], true),
        ("daemon", &["app-server"][..], false),
        ("profile", &["--profile", "x"][..], false),
    ] {
        let (mut session, id) = owner(name, args);
        let Inspection::Running(process) = inspect_native_process(id).await else {
            panic!("the fake session is not running");
        };
        let payload = json!({"native_id": "n", "cwd": stage.home, "process_id": id, "process_started": process.started});
        let before = stage.state(&format!("{name}-reference"), "codex_cli");
        let told = stage.drive("hook", &before, &payload.to_string());
        let told: Value = serde_json::from_slice(&told).unwrap();
        let expected = stage.hub.log().await;
        let state = DaemonState::new(stage.state(name, "codex_cli"));
        probe.run(&state, "agent", &js(&payload)).await.unwrap();
        let found = stage.hub.log().await;
        assert_eq!(!found.as_array().unwrap().is_empty(), probed, "{name}");
        // 1.0.3 gives PowerShell three seconds to say what process it is, and without that it does
        // not probe.
        if cfg!(unix) || !told["known"].is_null() {
            assert_eq!(
                told["known"]["started"], payload["process_started"],
                "{told}"
            );
            assert_eq!(found, expected, "{name} {told}");
        }
        #[cfg(windows)]
        Command::new("taskkill")
            .args(["/T", "/F", "/PID", &session.id().to_string()])
            .output()
            .unwrap();
        #[cfg(unix)]
        session.kill().unwrap();
        session.wait().unwrap();
    }
    // Windows holds the program of a process a moment after it ends.
    let _ = std::fs::remove_dir_all(&stage.root);
}

/// Windows has no way to ask a program to leave.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn claude_is_told_to_stop_before_it_is_killed() {
    let root = scratch("claude");
    let told = root.join("told");
    // It ignores the end of its input and records the signal.
    let script = executable(
        root.join("claude"),
        &format!(
            "#!/bin/sh\ntrap 'echo term > {}; exit 0' TERM\nwhile :; do sleep 0.05; done\n",
            told.display()
        ),
    );
    let claude = hub_daemon::chat::protocol::Executable {
        command: script.to_string_lossy().into_owned(),
        prefix: Vec::new(),
    };
    // Long enough for the first run of a new script to set its trap.
    let limit = std::time::Duration::from_secs(3);
    let env = [("PATH".to_owned(), "/bin".to_owned())];
    let answer = hub_daemon::quota::claude::read_claude_usage(&claude, &root, &env, limit).await;
    assert_eq!(answer.unwrap_err().0, "native_usage_timeout");
    assert_eq!(std::fs::read_to_string(told).unwrap().trim(), "term");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_claude_answer_is_invalid() {
    let root = scratch("oversized");
    // Lines of 16 bytes past 1 MiB without a control response: the limit falls on a line end.
    let says = write(
        root.join("says.cjs"),
        "process.stdout.write('{\"a\":\"1234567\"}\\n'.repeat(70000))",
    );
    let script = stand_in::runs(&root.join("claude"), &[says.to_str().unwrap()]);
    let claude = hub_daemon::chat::protocol::Executable {
        command: script.to_string_lossy().into_owned(),
        prefix: Vec::new(),
    };
    let limit = std::time::Duration::from_secs(10);
    let env = stand_in::of_the_system(&root, &root);
    let text = |text: std::ffi::OsString| text.into_string().unwrap();
    let env: Vec<_> = env.into_iter().map(|(k, v)| (text(k), text(v))).collect();
    let answer = hub_daemon::quota::claude::read_claude_usage(&claude, &root, &env, limit).await;
    assert_eq!(answer.unwrap_err().0, "native_usage_invalid");
    // The program that was ended keeps its folder until it is gone.
    let mut removed = std::fs::remove_dir_all(&root);
    for _ in 0..100 {
        if removed.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        removed = std::fs::remove_dir_all(&root);
    }
    removed.unwrap();
}

#[tokio::test]
async fn a_lease_runs_one_probe_and_backs_off() {
    let root = scratch("lease");
    let ran = || std::sync::atomic::AtomicU32::new(0);
    let count = ran();
    let attempt = |fails: bool| {
        let count = &count;
        with_quota_lease(&root, "profile", move || async move {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if fails {
                return Err(hub_daemon::quota::QuotaError("x".into()));
            }
            Ok(())
        })
    };
    let schedule = || {
        let directory = root.join("usage-probes");
        let file = std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|found| found == "json"))
            .unwrap();
        let record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let wait = record["next"].as_i64().unwrap()
            - std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
        // Rounded to seconds: the backoff of each failure.
        (
            (wait + 500) / 1000,
            record["failures"].as_u64().unwrap(),
            file,
        )
    };
    let due = |file: &Path, failures: u64| {
        std::fs::write(file, json!({"next": 0, "failures": failures}).to_string()).unwrap();
    };
    assert!(attempt(true).await.unwrap());
    let (wait, failures, file) = schedule();
    assert_eq!((wait, failures), (240, 1));
    assert!(!attempt(false).await.unwrap());
    due(&file, 3);
    assert!(attempt(true).await.unwrap());
    assert_eq!((schedule().0, schedule().1), (1800, 4));
    due(&file, 5);
    assert!(attempt(true).await.unwrap());
    assert_eq!(schedule().1, 5);
    due(&file, 2);
    assert!(attempt(false).await.unwrap());
    assert_eq!((schedule().0, schedule().1), (120, 0));
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 4);

    // A held lease stops the next collector until it is stale.
    due(&file, 0);
    let lock = file.with_extension("lock");
    std::fs::create_dir(&lock).unwrap();
    assert!(!attempt(false).await.unwrap());
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(61);
    files::dated(&lock, old);
    assert!(attempt(false).await.unwrap());
    assert!(!lock.exists());
    std::fs::remove_dir_all(root).unwrap();
}
