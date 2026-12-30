//! State, configuration and hub client against the daemon of 1.0.2. Needs `node` and
//! `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use hub_daemon::config::{LoadOptions, System, api_base, load_config};
use hub_daemon::state::{Credentials, DaemonState, ManagedFiles};
use hub_daemon::sync::{
    Backoff, ControlPlaneError, Report, SnapshotSync, SyncClient, desktop_session, enroll_machine,
    enroll_with_session,
};
use hub_js::JsValue;
use serde_json::{Value, json};

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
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
