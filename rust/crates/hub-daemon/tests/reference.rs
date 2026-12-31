//! State, configuration and hub client against the daemon of 1.0.2. Needs `node` and
//! `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use hub_daemon::config::{
    GATEWAY_IMAGE_ENV, GATEWAY_RUNTIME_ENV, LoadOptions, System, api_base, gateway_launch,
    load_config,
};
use hub_daemon::state::{Credentials, DaemonState, ManagedFiles};
use hub_daemon::sync::{
    Backoff, ControlPlaneError, Report, SnapshotSync, SyncClient, desktop_session, enroll_machine,
    enroll_with_session,
};
use hub_js::JsValue;
use serde_json::{Value, json};

fn repository() -> PathBuf {
    PathBuf::from(env!("AGENTHUB_REFERENCE"))
}

fn node(argument: &str) -> Command {
    let mut command = Command::new("node");
    command
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/daemon-reference.mjs"))
        .arg(argument)
        .env("REPOSITORY", repository());
    command
}

fn reference() -> Value {
    let output = node("observe").output().unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| unreachable!("{}", String::from_utf8_lossy(&output.stderr)))
}

struct Hub {
    child: Child,
    origin: String,
}

impl Hub {
    fn start() -> Self {
        let mut child = node("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut origin = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut origin)
            .unwrap();
        Self {
            child,
            origin: origin.trim().to_owned(),
        }
    }

    async fn get(&self, path: &str) -> String {
        let response = reqwest::get(format!("{}{path}", self.origin))
            .await
            .unwrap();
        response.text().await.unwrap()
    }

    async fn script(&self, name: &str) {
        self.get(&format!("/__script/{name}")).await;
    }

    async fn log(&self) -> Value {
        serde_json::from_str(&self.get("/__log").await).unwrap()
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

fn parsed(value: &Value) -> JsValue {
    hub_js::parse(&value.to_string()).unwrap()
}

fn plain(value: &JsValue) -> Value {
    serde_json::from_str(&hub_js::stringify(value)).unwrap()
}

fn attempt<T>(result: Result<T, ControlPlaneError>, shown: impl FnOnce(T) -> Value) -> Value {
    match result {
        Ok(value) => json!({ "value": shown(value) }),
        Err(error) => json!({ "error": error.message, "status": error.status }),
    }
}

fn state_observations(root: &Path, snapshot: &JsValue) -> Value {
    let state = DaemonState::new(root.join("state"));
    state
        .save_credentials(&Credentials {
            control_plane_url: "http://h".into(),
            machine_id: "m".into(),
            user_email: "synthetic@example.invalid".into(),
            token: "secret".into(),
        })
        .unwrap();
    state.save_snapshot(snapshot).unwrap();
    state
        .save_snapshot(&parsed(
            &json!({ "agent_instance_id": "2", "snapshot_hash": "h2" }),
        ))
        .unwrap();
    let agents = [
        parsed(&json!({ "id": "a", "cli_kind": "kiro", "10": true, "2": [] })),
        parsed(&json!({})),
    ];
    state.save_agents(&agents).unwrap();
    for (agent, kind, home, written, removed, drift) in [
        ("b", "kiro", "/h", vec!["x"], vec![], vec![]),
        ("B", "codex_cli", "/h", vec![], vec!["y"], vec!["z"]),
        ("b", "kiro", "/h2", vec![], vec![], vec![]),
    ] {
        let owned = |items: Vec<&str>| items.into_iter().map(str::to_owned).collect();
        state
            .record_managed(ManagedFiles {
                agent_id: agent.into(),
                cli_kind: kind.into(),
                home: home.into(),
                written: owned(written),
                removed: owned(removed),
                drift: owned(drift),
            })
            .unwrap();
    }
    let ports = [
        state.port_for("z", 100, |_| true).unwrap(),
        state.port_for("a", 100, |port| port != 101).unwrap(),
        state.port_for("z", 500, |_| true).unwrap(),
        state.port_for("10", 100, |_| true).unwrap(),
    ];
    let full = state.port_for("none", 1, |_| false).unwrap_err().0;
    let mut files = serde_json::Map::new();
    for name in [
        "credentials.json",
        "snapshots/agent_1.json",
        "snapshots/2.json",
        "agents.json",
        "managed.json",
        "ports.json",
    ] {
        let content = std::fs::read_to_string(state.root().join(name)).unwrap();
        files.insert(name.into(), content.into());
    }
    let mut described = plain(&state.describe());
    described["state_dir"] = "<root>".into();
    json!({
        "files": files,
        "ports": ports,
        "full": { "error": full, "status": 0 },
        "hashes": [state.known_hash("agent/1"), state.known_hash("absent")],
        "ids": state.snapshot_agent_ids(),
        "prepared": state.hub_prepared(),
        "described": described,
    })
}

#[test]
fn state_files_are_written_as_1_0_2_writes_them() {
    let expected = reference();
    let root = std::env::temp_dir().join(format!("hub-daemon-state-{}", std::process::id()));
    let snapshot = parsed(&json!({
        "agent_instance_id": "agent/1", "snapshot_hash": "h1", "servers": [], "skills": [],
        "denied": [], "n": 1.5, "text": "á\u{2028}\"",
    }));
    let actual = state_observations(&root, &snapshot);
    for (key, value) in expected["state"].as_object().unwrap() {
        assert_eq!(&actual[key], value, "{key}");
    }
    let state = DaemonState::new(root.join("state"));
    let token = state.gateway_token("a").unwrap();
    assert_eq!(token.len(), 43);
    assert_eq!(state.gateway_token("a").unwrap(), token);
    state.drop_gateway_token("a").unwrap();
    assert_ne!(state.gateway_token("a").unwrap(), token);
    let secret = state.hub_secret().unwrap();
    assert!(state.hub_prepared() && state.hub_secret().unwrap() == secret);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [state.credentials_path(), state.hub_path()] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn configuration_is_resolved_as_1_0_2_resolves_it() {
    let expected = reference();
    let home = PathBuf::from(expected["home"].as_str().unwrap());
    for case in expected["config"].as_array().unwrap() {
        let env = |name: &str| case["env"][name].as_str().map(str::to_owned);
        let system = System {
            env: &env,
            home: home.clone(),
        };
        let actual = match load_config(LoadOptions::default(), &system) {
            Ok(config) => json!({ "value": {
                "controlPlaneUrl": config.control_plane_url,
                "stateDir": config.state_dir, "home": config.home,
                "gatewayHost": config.gateway_host, "gatewayBasePort": config.gateway_base_port,
                "gatewayPath": config.gateway_path, "gatewayTransport": config.gateway_transport,
                "pollSeconds": config.poll_seconds, "rosterSeconds": config.roster_seconds,
                "requestTimeout": plain(&JsValue::Number(config.request_timeout)),
                "tokenFromEnv": config.token_from_env, "local": config.local,
                "hubHost": config.hub_host, "hubPort": config.hub_port,
                "consoleDist": config.console_dist,
            } }),
            Err(error) => json!({ "error": error.0, "status": 0 }),
        };
        assert_eq!(actual, case["result"], "{}", case["env"]);
    }
    let bases: Vec<String> = ["http://a/", "http://a/api", "http://a/api//", "  "]
        .into_iter()
        .map(|url| api_base(url).unwrap_or_else(|error| error.0))
        .collect();
    assert_eq!(json!(bases), expected["bases"]);
}

fn client(hub: &Hub, path: &str, attempts: u32) -> Arc<SyncClient> {
    let mut client = SyncClient::new(&format!("{}{path}", hub.origin), "token").unwrap();
    client.max_attempts = attempts;
    client.backoff = Backoff {
        base: 0.0,
        ..Backoff::default()
    };
    Arc::new(client)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hub_is_asked_and_answered_as_in_1_0_2() {
    let expected = reference();
    let hub = Hub::start();

    hub.script("client").await;
    let api = client(&hub, "/api/", 3);
    let mut seen = Vec::new();
    for _ in 0..9 {
        seen.push(attempt(api.bootstrap().await, |value| plain(&value)));
    }
    for agents in [vec![parsed(&json!({ "cli_kind": "kiro" }))], Vec::new()] {
        let registered = api.register_agents("m", &agents).await;
        seen.push(attempt(registered, |items| plain(&JsValue::Array(items))));
    }
    let report = Report {
        connected: Some(false),
        listed_hash: Some(String::new()),
        unmanaged: Some(parsed(&json!({ "b": 1 }))),
        drift_detail: Some("d".into()),
        ..Report::default()
    };
    seen.push(attempt(api.report("a", report).await, |()| Value::Null));
    let skills = api
        .put_external_skills(&[parsed(&json!({ "slug": "s" }))])
        .await;
    seen.push(attempt(skills, |outcome| {
        let skipped: Vec<Value> = outcome
            .skipped
            .iter()
            .map(|(slug, reason)| json!({ "slug": slug, "reason": reason }))
            .collect();
        json!({ "created": outcome.created, "updated": outcome.updated, "removed": outcome.removed, "skipped": skipped })
    }));
    let call = parsed(&json!({
        "agent_id": "a", "server_slug": "s", "tool_name": "t", "exposed_name": "s_t",
        "decision": "allow", "denial_reason": "", "args_digest": "d", "duration_ms": 3, "error": "",
    }));
    seen.push(attempt(api.report_tool_call(call).await, |()| Value::Null));
    let explained = api.explain("a b", "mcp_tool", "x&y=z").await;
    seen.push(attempt(explained, |value| plain(&value)));
    for (index, expected) in expected["client"].as_array().unwrap().iter().enumerate() {
        assert_eq!(&seen[index], expected, "call {index}");
    }
    assert_eq!(hub.log().await, expected["clientLog"]);

    hub.script("snapshots").await;
    let root = std::env::temp_dir().join(format!("hub-daemon-sync-{}", std::process::id()));
    let state = Arc::new(DaemonState::new(root.clone()));
    let mut rounds = SnapshotSync::new(client(&hub, "/api", 2), state);
    rounds.poll_seconds = 7;
    for (round, expected) in expected["rounds"].as_array().unwrap().iter().enumerate() {
        let wait = (round == 3).then_some(0);
        let outcome = rounds.refresh("agent/1", wait).await.unwrap();
        let degraded: Vec<String> = rounds.degraded_agents().into_keys().collect();
        let actual = json!({
            "agentId": outcome.agent_id, "source": outcome.source.as_str(),
            "snapshot": outcome.snapshot.as_ref().map(plain), "error": outcome.error,
            "described": outcome.describe(), "degraded": degraded,
        });
        assert_eq!(&actual, expected, "round {round}");
    }
    let unnamed = rounds.refresh("x", None).await.unwrap_err().0;
    assert_eq!(json!(unnamed), expected["unnamed"]["error"]);
    assert_eq!(hub.log().await, expected["roundsLog"]);
    std::fs::remove_dir_all(root).unwrap();

    hub.script("enroll").await;
    let api = format!("{}/api", hub.origin);
    let enrolled = |found: hub_daemon::sync::Enrollment| json!({ "machine": plain(&found.machine), "token": found.token });
    let session =
        |(token, user): (String, JsValue)| json!({ "accessToken": token, "user": plain(&user) });
    let mut seen = Vec::new();
    for email in ["synthetic@example.invalid", "e", "e"] {
        let result = enroll_machine(&api, email, "p", "host", "", "").await;
        seen.push(attempt(result, enrolled));
    }
    for _ in 0..3 {
        seen.push(attempt(desktop_session(&api, "boot").await, session));
    }
    let direct = enroll_with_session(&format!("{api}/"), "s", "h", "o", "1").await;
    seen.push(attempt(direct, enrolled));
    for (index, expected) in expected["enroll"].as_array().unwrap().iter().enumerate() {
        assert_eq!(&seen[index], expected, "enrollment {index}");
    }
    assert_eq!(hub.log().await, expected["enrollLog"]);
}

fn state_reference(mode: &str, root: &Path) -> Value {
    let output = Command::new("node")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/state-reference.mjs"))
        .arg(mode)
        .arg(root)
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| unreachable!("{}", String::from_utf8_lossy(&output.stderr)))
}

fn loaded(state: &DaemonState) -> Value {
    let credentials = state.load_credentials().map(|found| {
        json!({
            "controlPlaneUrl": found.control_plane_url, "machineId": found.machine_id,
            "userEmail": found.user_email, "token": found.token,
        })
    });
    let managed: Vec<Value> = state
        .load_managed()
        .into_iter()
        .map(|entry| {
            json!({
                "agentId": entry.agent_id, "cliKind": entry.cli_kind, "home": entry.home,
                "written": entry.written, "removed": entry.removed, "drift": entry.drift,
            })
        })
        .collect();
    let ports: serde_json::Map<String, Value> = state
        .ports()
        .into_iter()
        .map(|(agent, port)| (agent, port.into()))
        .collect();
    json!({
        "credentials": credentials,
        "snapshot": state.load_snapshot("agent/1").as_ref().map(plain),
        "hash": state.known_hash("agent/1"),
        "ids": state.snapshot_agent_ids(),
        "agents": state.load_agents().iter().map(plain).collect::<Vec<_>>(),
        "managed": managed,
        "ports": ports,
        "token": state.gateway_token("a").unwrap(),
        "secret": state.hub_secret().unwrap(),
        "prepared": state.hub_prepared(),
    })
}

#[test]
fn a_state_directory_passes_between_the_versions() {
    let base = std::env::temp_dir().join(format!("hub-daemon-both-{}", std::process::id()));
    let theirs = base.join("written-by-1.0.2");
    let expected = state_reference("write", &theirs);
    assert_eq!(loaded(&DaemonState::new(theirs)), expected);

    let ours = base.join("written-by-rust");
    let state = DaemonState::new(ours.clone());
    state
        .save_credentials(&Credentials {
            control_plane_url: "http://h".into(),
            machine_id: "m".into(),
            user_email: "synthetic@example.invalid".into(),
            token: "secret".into(),
        })
        .unwrap();
    let snapshot = json!({ "agent_instance_id": "agent/1", "snapshot_hash": "h1", "n": 1.5, "text": "á\u{2028}\"" });
    state.save_snapshot(&parsed(&snapshot)).unwrap();
    state
        .save_agents(&[parsed(
            &json!({ "id": "a", "cli_kind": "kiro", "10": true, "2": [] }),
        )])
        .unwrap();
    state
        .record_managed(ManagedFiles {
            agent_id: "a".into(),
            cli_kind: "kiro".into(),
            home: "/h".into(),
            written: vec!["x".into()],
            removed: Vec::new(),
            drift: vec!["z".into()],
        })
        .unwrap();
    state.port_for("a", 100, |_| true).unwrap();
    let written = loaded(&state);
    assert_eq!(state_reference("load", &ours), written);
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn the_launch_of_the_bridge_keeps_the_command_of_1_0_2() {
    let runtime = std::env::current_exe().unwrap();
    let script = "const { pathToFileURL } = await import('node:url'); \
         const c = await import(pathToFileURL(process.argv[2] + '/packages/daemon/dist/config.js').href); \
         process.stdout.write(JSON.stringify(c.resolveGatewayLaunch({ electron: true, pkg: false, \
         execPath: '/x', appImagePath: null, packagedAppRoot: '/app', devEntry: '', cliEntry: '', \
         gatewayRuntime: process.argv[1] })))";
    let output = Command::new("node")
        .args(["--input-type=module", "-e", script])
        .arg(&runtime)
        .arg(repository())
        .output()
        .unwrap();
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
    let shown = |launch: hub_daemon::config::GatewayLaunch| {
        let env: serde_json::Map<String, Value> = launch
            .env
            .into_iter()
            .map(|(name, value)| (name, value.into()))
            .collect();
        json!({ "command": launch.command, "args": launch.args, "env": env })
    };
    let stable =
        |name: &str| (name == GATEWAY_RUNTIME_ENV).then(|| runtime.to_string_lossy().into_owned());
    assert_eq!(
        shown(gateway_launch(&stable, Path::new("/bin/hub"))),
        expected
    );
    let none = |_: &str| None;
    assert_eq!(
        shown(gateway_launch(&none, Path::new("/bin/hub"))),
        json!({ "command": "/bin/hub", "args": ["--agenthub-headless"], "env": {} })
    );
    let image = |name: &str| (name == "APPIMAGE").then(|| "/a/Hub.AppImage".to_owned());
    assert_eq!(
        shown(gateway_launch(&image, Path::new("/tmp/mount/hub"))),
        json!({ "command": "/a/Hub.AppImage", "args": ["--agenthub-headless"], "env": {} })
    );
    let given = |name: &str| match name {
        GATEWAY_IMAGE_ENV => Some("/a/Hub.AppImage".to_owned()),
        "APPIMAGE" => Some("/a/Terminal.AppImage".to_owned()),
        _ => None,
    };
    assert_eq!(
        shown(gateway_launch(&given, Path::new("/tmp/mount/hub"))),
        json!({ "command": "/a/Hub.AppImage", "args": ["--agenthub-headless"], "env": {} })
    );
}

#[test]
fn concurrent_changes_of_the_state_are_all_kept() {
    let root = std::env::temp_dir().join(format!("hub-daemon-threads-{}", std::process::id()));
    let state = DaemonState::new(root.clone());
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let state = &state;
            scope.spawn(move || {
                for agent in (thread..200).step_by(8) {
                    let agent = format!("agent-{agent}");
                    state.gateway_token(&agent).unwrap();
                    state.port_for(&agent, 1000, |_| true).unwrap();
                    state
                        .record_managed(ManagedFiles {
                            agent_id: agent,
                            ..ManagedFiles::default()
                        })
                        .unwrap();
                }
            });
        }
    });
    let tokens = std::fs::read_to_string(state.gateway_tokens_path()).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&tokens)
            .unwrap()
            .as_object()
            .unwrap()
            .len(),
        200
    );
    assert_eq!(state.ports().len(), 200);
    assert_eq!(state.load_managed().len(), 200);
    std::fs::remove_dir_all(root).unwrap();
}
