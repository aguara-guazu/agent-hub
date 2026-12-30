use std::collections::VecDeque;
use std::error::Error;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_contracts::Secret;
use hub_js::JsValue;
use hub_net::{
    AdmissionAttempt, AdmissionGrant, AdmissionPort, HubNetwork, JoinAccepted, JoinCoordinator,
    JoinLeader, JoinPeer, JoinResult, NetError, NetFuture, NetworkConfig, NetworkTopic,
    PeerSession, authenticate_connection, code_key, identity,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const LARGE_BYTES: usize = 1_100_000;

struct Admission {
    key: Secret,
    completed: Mutex<usize>,
}

impl AdmissionPort for Admission {
    fn admit(&self, attempt: AdmissionAttempt) -> NetFuture<'_, Option<AdmissionGrant>> {
        Box::pin(async move {
            if !attempt.proof_valid(&self.key)? {
                return Ok(None);
            }
            Ok(Some(AdmissionGrant {
                key: self.key.clone(),
                roster: command(vec![("version", JsValue::Number(1.0))]),
                project: (attempt.protocol == 2).then(|| command(vec![("status", text("none"))])),
            }))
        })
    }

    fn complete(&self, _accepted: JoinAccepted) -> NetFuture<'_, ()> {
        Box::pin(async move {
            *self
                .completed
                .lock()
                .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))? += 1;
            Ok(())
        })
    }
}

struct JsonProcess {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    buffered: VecDeque<JsValue>,
    next_id: u64,
}

impl Drop for JsonProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl JsonProcess {
    async fn spawn(mut command: Command) -> TestResult<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("child has no stdin"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("child has no stdout"))?;
        Ok(Self {
            child,
            stdin,
            lines: BufReader::new(output).lines(),
            buffered: VecDeque::new(),
            next_id: 1,
        })
    }

    async fn command(&mut self, mut value: JsValue) -> TestResult<JsValue> {
        let id = self.next_id;
        self.next_id += 1;
        let JsValue::Object(fields) = &mut value else {
            return Err(std::io::Error::other("command is not an object").into());
        };
        fields.push(("id".into(), JsValue::Number(id as f64)));
        self.stdin
            .write_all(hub_js::stringify(&value).as_bytes())
            .await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;
        if let Some(index) = self
            .buffered
            .iter()
            .position(|item| number_field(item, "id") == Some(id as f64))
        {
            return self
                .buffered
                .remove(index)
                .ok_or_else(|| std::io::Error::other("buffered reply disappeared").into());
        }
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await??
                .ok_or_else(|| std::io::Error::other("child exited before command reply"))?;
            let item = hub_js::parse(&line)?;
            if number_field(&item, "id") == Some(id as f64) {
                if !matches!(item.get("ok"), Some(JsValue::Bool(true))) {
                    return Err(std::io::Error::other(format!(
                        "Node command failed: {}",
                        hub_js::stringify(&item)
                    ))
                    .into());
                }
                return Ok(item);
            }
            self.buffered.push_back(item);
        }
    }

    async fn event(&mut self, name: &str) -> TestResult<JsValue> {
        if let Some(index) = self
            .buffered
            .iter()
            .position(|value| text_field(value, "event").as_deref() == Some(name))
        {
            return self
                .buffered
                .remove(index)
                .ok_or_else(|| std::io::Error::other("buffered event disappeared").into());
        }
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await??
                .ok_or_else(|| std::io::Error::other("child exited before expected event"))?;
            let value = hub_js::parse(&line)?;
            if text_field(&value, "event").as_deref() == Some(name) {
                return Ok(value);
            }
            self.buffered.push_back(value);
        }
    }

    async fn frame(&mut self, marker: &str) -> TestResult<JsValue> {
        if let Some(index) = self.buffered.iter().position(|value| {
            text_field(value, "event").as_deref() == Some("frame")
                && text_field(value, "marker").as_deref() == Some(marker)
        }) {
            return self
                .buffered
                .remove(index)
                .ok_or_else(|| std::io::Error::other("buffered frame disappeared").into());
        }
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await??
                .ok_or_else(|| std::io::Error::other("child exited before expected frame"))?;
            let value = hub_js::parse(&line)?;
            if text_field(&value, "event").as_deref() == Some("frame")
                && text_field(&value, "marker").as_deref() == Some(marker)
            {
                return Ok(value);
            }
            self.buffered.push_back(value);
        }
    }

    async fn kill(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn repository() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

async fn build_fixture() -> TestResult<Fixture> {
    let repository = repository();
    let prepared = ["esbuild", "hyperdht", "hyperswarm"]
        .iter()
        .all(|package| repository.join("node_modules").join(package).exists());
    if !prepared {
        return Err(std::io::Error::other(format!(
            "faltan dependencias para interop 1.0.1; ejecutá `npm ci --prefix {}` antes de las pruebas",
            repository.display()
        ))
        .into());
    }
    let root = std::env::temp_dir().join(format!(
        "agenthub-hub-net-1.0.1-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&root)?;
    let status = Command::new("node")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/build-1.0.1.mjs"))
        .arg(&repository)
        .arg(&root)
        .current_dir(&repository)
        .status()
        .await?;
    if !status.success() {
        return Err(std::io::Error::other("no se pudo armar el fixture 1.0.1").into());
    }
    Ok(Fixture { root })
}

async fn bootstrap(fixture: &Fixture) -> TestResult<(JsonProcess, u16)> {
    let mut command = Command::new("node");
    command.arg(fixture.path("node/bootstrap.mjs"));
    let mut process = JsonProcess::spawn(command).await?;
    let ready = process.event("ready").await?;
    let port = number_field(&ready, "bootstrap_port")
        .ok_or_else(|| std::io::Error::other("bootstrap port missing"))? as u16;
    Ok((process, port))
}

async fn real_hub(
    fixture: &Fixture,
    bootstrap: u16,
    topic: [u8; 32],
    server: bool,
    client: bool,
    name: &str,
) -> TestResult<JsonProcess> {
    let mut command = Command::new("node");
    command
        .arg(fixture.path("node/real-hub.mjs"))
        .arg(bootstrap.to_string())
        .arg(hex::encode(topic))
        .arg(if server { "1" } else { "0" })
        .arg(if client { "1" } else { "0" })
        .arg(name);
    let mut process = JsonProcess::spawn(command).await?;
    process.event("ready").await?;
    Ok(process)
}

async fn rust_network(
    bootstrap: u16,
    topic: [u8; 32],
    server: bool,
    client: bool,
) -> TestResult<HubNetwork> {
    let mut network = HubNetwork::start(NetworkConfig {
        bootstrap: vec![format!("127.0.0.1:{bootstrap}")],
        bind_host: "127.0.0.1".to_owned(),
        max_peers: 8,
    })
    .await?;
    network
        .reconcile_topics(&[NetworkTopic {
            topic,
            server,
            client,
        }])
        .await?;
    Ok(network)
}

fn rust_identity() -> Result<hub_net::Identity, NetError> {
    identity(
        Some(Secret::new("CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk")),
        "Rust product",
    )
}

async fn session(network: &mut HubNetwork) -> TestResult<PeerSession> {
    let connection = tokio::time::timeout(Duration::from_secs(60), network.next_connection())
        .await?
        .ok_or_else(|| std::io::Error::other("network stopped before connection"))?;
    let identity = rust_identity()?;
    Ok(authenticate_connection(connection, &identity, network.public_key(), &[]).await?)
}

fn join_peer(session: &PeerSession) -> Result<JoinPeer, NetError> {
    Ok(JoinPeer {
        identity: session.identity.clone(),
        local_hub_id: rust_identity()?.public().id.clone(),
        local_noise: session.local_noise.clone(),
        remote_noise: session.remote_noise.clone(),
    })
}

async fn expect_probe(session: &mut PeerSession) -> TestResult {
    let frame = tokio::time::timeout(Duration::from_secs(60), session.next_frame())
        .await??
        .ok_or_else(|| std::io::Error::other("peer closed before probe"))?;
    assert_eq!(
        text_field(&frame.value, "type").as_deref(),
        Some("ih_probe")
    );
    assert_eq!(
        text_field(&frame.value, "payload").map(|payload| payload.len()),
        Some(LARGE_BYTES)
    );
    Ok(())
}

fn text_field(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .and_then(|text| text.to_utf8())
}

fn number_field(value: &JsValue, key: &str) -> Option<f64> {
    match value.get(key) {
        Some(JsValue::Number(number)) => Some(*number),
        _ => None,
    }
}

fn command(fields: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

fn join(marker: &str) -> JsValue {
    command(vec![("type", text("ih_join")), ("marker", text(marker))])
}

fn add_topic(topic: [u8; 32], server: bool, client: bool) -> JsValue {
    command(vec![
        ("cmd", text("add_topic")),
        ("topic", text(&hex::encode(topic))),
        ("server", JsValue::Bool(server)),
        ("client", JsValue::Bool(client)),
    ])
}

fn send_deep(depth: u32) -> JsValue {
    command(vec![
        ("cmd", text("send_deep")),
        ("depth", JsValue::Number(f64::from(depth))),
    ])
}

fn set_join_code(code: &Secret) -> JsValue {
    command(vec![
        ("cmd", text("set_join_code")),
        ("code", text(code.expose())),
    ])
}

fn start_join(topic: [u8; 32], code: &Secret, request: &str, nonce: &str, protocol: u8) -> JsValue {
    command(vec![
        ("cmd", text("start_join")),
        ("topic", text(&hex::encode(topic))),
        ("code", text(code.expose())),
        ("request", text(request)),
        ("nonce", text(nonce)),
        ("protocol", JsValue::Number(f64::from(protocol))),
    ])
}

fn try_join(topic: [u8; 32], marker: &str) -> JsValue {
    command(vec![
        ("cmd", text("try_join")),
        ("topic", text(&hex::encode(topic))),
        ("marker", text(marker)),
    ])
}

async fn node_try_join(process: &mut JsonProcess, topic: [u8; 32], marker: &str) -> TestResult {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let sent = process.command(try_join(topic, marker)).await?;
        if matches!(sent.get("sent"), Some(JsValue::Bool(true))) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(std::io::Error::other("1.0.1 never associated the live topic").into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_topic(session: &mut PeerSession, topic: [u8; 32]) -> TestResult {
    if session.topics().contains(&topic) {
        return Ok(());
    }
    let topics = tokio::time::timeout(Duration::from_secs(60), session.topics_changed()).await??;
    if !topics.contains(&topic) {
        return Err(std::io::Error::other("topic update did not include rendezvous").into());
    }
    Ok(())
}

async fn wait_topic_removed(session: &mut PeerSession, topic: [u8; 32]) -> TestResult {
    if !session.topics().contains(&topic) {
        return Ok(());
    }
    let topics = tokio::time::timeout(Duration::from_secs(60), session.topics_changed()).await??;
    if topics.contains(&topic) {
        return Err(std::io::Error::other("topic removal update kept rendezvous").into());
    }
    Ok(())
}

async fn expect_join(session: &mut PeerSession, marker: &str) -> TestResult {
    let frame = tokio::time::timeout(Duration::from_secs(60), session.next_frame())
        .await??
        .ok_or_else(|| std::io::Error::other("peer closed before ih_join"))?;
    assert_eq!(text_field(&frame.value, "type").as_deref(), Some("ih_join"));
    assert_eq!(text_field(&frame.value, "marker").as_deref(), Some(marker));
    Ok(())
}

fn probe(marker: &str) -> JsValue {
    JsValue::Object(vec![
        ("type".into(), JsValue::String("ih_probe".into())),
        ("marker".into(), JsValue::String(marker.into())),
        (
            "payload".into(),
            JsValue::String("R".repeat(LARGE_BYTES).as_str().into()),
        ),
    ])
}

async fn run() -> TestResult {
    let fixture = build_fixture().await?;
    let (mut bootstrap_process, bootstrap) = bootstrap(&fixture).await?;

    let node_server_topic = [0x71; 32];
    let node_server_join = [0x73; 32];
    let mut node_server = real_hub(
        &fixture,
        bootstrap,
        node_server_topic,
        true,
        false,
        "node-server",
    )
    .await?;
    let mut rust_client = rust_network(bootstrap, node_server_topic, false, true).await?;
    let mut first = session(&mut rust_client).await?;
    node_server.event("connected").await?;
    expect_probe(&mut first).await?;
    node_server.command(send_deep(999)).await?;
    let deep = tokio::time::timeout(Duration::from_secs(60), first.next_frame())
        .await??
        .ok_or_else(|| std::io::Error::other("peer closed before deep frame"))?;
    assert_eq!(text_field(&deep.value, "type").as_deref(), Some("ih_deep"));
    drop(deep);
    assert!(
        first
            .send_join(&node_server_join, &join("blocked"))
            .await
            .is_err()
    );
    node_server
        .command(add_topic(node_server_join, true, false))
        .await?;
    rust_client
        .reconcile_topics(&[
            NetworkTopic {
                topic: node_server_topic,
                server: false,
                client: true,
            },
            NetworkTopic {
                topic: node_server_join,
                server: false,
                client: true,
            },
        ])
        .await?;
    wait_topic(&mut first, node_server_join).await?;
    let node_code = Secret::new("node-owner-code-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    node_server.command(set_join_code(&node_code)).await?;
    let completion = Arc::new(Admission {
        key: code_key(&node_code),
        completed: Mutex::new(0),
    });
    let rust_joiner = JoinCoordinator::new(Arc::clone(&completion));
    let request = rust_joiner.begin(
        &join_peer(&first)?,
        &completion.key,
        JoinLeader {
            id: "rust-leader".to_owned(),
            label: "Rust leader".to_owned(),
        },
        "018f47f2-a667-7ba4-a43f-f4ac61844f4f",
        "GGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGG",
        1_000,
    )?;
    first.send_join(&node_server_join, &request).await?;
    let response = tokio::time::timeout(Duration::from_secs(60), first.next_frame())
        .await??
        .ok_or_else(|| std::io::Error::other("Node creator sent no join result"))?;
    let joined = rust_joiner
        .handle_result(&join_peer(&first)?, &response.value, response.bytes, 1_001)
        .await?;
    assert_eq!(joined, JoinResult::Accepted { legacy: false });
    assert_eq!(
        *completion
            .completed
            .lock()
            .map_err(|_| std::io::Error::other("join completion lock poisoned"))?,
        1
    );
    rust_client
        .reconcile_topics(&[NetworkTopic {
            topic: node_server_topic,
            server: false,
            client: true,
        }])
        .await?;
    wait_topic_removed(&mut first, node_server_join).await?;
    assert!(
        first
            .send_join(&node_server_join, &join("removed"))
            .await
            .is_err()
    );
    first.close().await;
    rust_client.shutdown().await?;

    let mut rust_client = rust_network(bootstrap, node_server_topic, false, true).await?;
    rust_client
        .reconcile_topics(&[
            NetworkTopic {
                topic: node_server_topic,
                server: false,
                client: true,
            },
            NetworkTopic {
                topic: node_server_join,
                server: false,
                client: true,
            },
        ])
        .await?;
    let mut second = session(&mut rust_client).await?;
    node_server.event("connected").await?;
    expect_probe(&mut second).await?;
    wait_topic(&mut second, node_server_join).await?;
    second
        .send_join(&node_server_join, &join("rust-client-reconnected"))
        .await?;
    node_server.frame("rust-client-reconnected").await?;
    second.close().await;
    rust_client.shutdown().await?;
    node_server.kill().await;

    let node_client_topic = [0x72; 32];
    let node_client_join = [0x74; 32];
    let mut rust_server = rust_network(bootstrap, node_client_topic, true, false).await?;
    let mut node_client_one = real_hub(
        &fixture,
        bootstrap,
        node_client_topic,
        false,
        true,
        "node-client-1",
    )
    .await?;
    let mut third = session(&mut rust_server).await?;
    let first_connected = node_client_one.event("connected").await?;
    expect_probe(&mut third).await?;
    rust_server
        .reconcile_topics(&[
            NetworkTopic {
                topic: node_client_topic,
                server: true,
                client: false,
            },
            NetworkTopic {
                topic: node_client_join,
                server: true,
                client: false,
            },
        ])
        .await?;
    node_client_one
        .command(add_topic(node_client_join, false, true))
        .await?;
    node_try_join(&mut node_client_one, node_client_join, "node-client-live").await?;
    expect_join(&mut third, "node-client-live").await?;
    let rust_code = Secret::new("rust-owner-code-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let admission = Arc::new(Admission {
        key: code_key(&rust_code),
        completed: Mutex::new(0),
    });
    let rust_creator = JoinCoordinator::new(Arc::clone(&admission));
    let v2_request = "018f47f2-a668-7ba4-a43f-f4ac61844f4f";
    let sent = node_client_one
        .command(start_join(
            node_client_join,
            &rust_code,
            v2_request,
            "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHH",
            2,
        ))
        .await?;
    assert!(matches!(sent.get("sent"), Some(JsValue::Bool(true))));
    let join_frame = tokio::time::timeout(Duration::from_secs(60), third.next_frame())
        .await??
        .ok_or_else(|| std::io::Error::other("Node sent no V2 join"))?;
    let join_response = rust_creator
        .handle_request(
            &join_peer(&third)?,
            &join_frame.value,
            join_frame.bytes,
            2_000,
        )
        .await?;
    third.send(&join_response).await?;
    node_client_one.event("join_complete").await?;
    node_client_one.kill().await;
    let closed = tokio::time::timeout(Duration::from_secs(30), third.next_frame()).await?;
    if !matches!(closed, Ok(None) | Err(_)) {
        return Err(std::io::Error::other("Rust did not detect abrupt Node death").into());
    }
    third.close().await;

    let mut node_client_two = real_hub(
        &fixture,
        bootstrap,
        node_client_topic,
        false,
        true,
        "node-client-2",
    )
    .await?;
    let mut fourth = session(&mut rust_server).await?;
    let second_connected = node_client_two.event("connected").await?;
    expect_probe(&mut fourth).await?;
    assert_ne!(
        text_field(&first_connected, "local_noise"),
        text_field(&second_connected, "local_noise")
    );
    node_client_two
        .command(add_topic(node_client_join, false, true))
        .await?;
    node_try_join(
        &mut node_client_two,
        node_client_join,
        "node-client-reconnected",
    )
    .await?;
    expect_join(&mut fourth, "node-client-reconnected").await?;
    let v1_request = "018f47f2-a669-7ba4-a43f-f4ac61844f4f";
    let sent = node_client_two
        .command(start_join(
            node_client_join,
            &rust_code,
            v1_request,
            "IIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIII",
            1,
        ))
        .await?;
    assert!(matches!(sent.get("sent"), Some(JsValue::Bool(true))));
    let join_frame = tokio::time::timeout(Duration::from_secs(60), fourth.next_frame())
        .await??
        .ok_or_else(|| std::io::Error::other("Node sent no V1 join"))?;
    let join_response = rust_creator
        .handle_request(
            &join_peer(&fourth)?,
            &join_frame.value,
            join_frame.bytes,
            3_000,
        )
        .await?;
    assert!(join_response.get("version").is_none());
    fourth.send(&join_response).await?;
    node_client_two.event("join_complete").await?;
    fourth.send(&probe("rust-server-2")).await?;
    node_client_two.frame("rust-server-2").await?;

    fourth.close().await;
    rust_server.shutdown().await?;
    node_client_two.kill().await;
    bootstrap_process.kill().await;
    Ok(())
}

#[test]
fn real_agent_hub_1_0_1_connects_both_ways_and_reconnects() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(hub_js::JSON_THREAD_STACK)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(210), run())
            .await
            .map_err(|_| std::io::Error::other("interop test timed out"))??;
        Ok(())
    })
}
