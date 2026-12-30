use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_contracts::Secret;
use hub_js::JsValue;
use tokio::process::Command;

use hub_net::{
    AdmissionAttempt, AdmissionGrant, AdmissionPort, HubNetwork, JoinAccepted, JoinCoordinator,
    JoinLeader, JoinPeer, JoinResult, NetError, NetFuture, NetworkConfig, NetworkTopic,
    OutgoingJoin, PeerSession, authenticate_connection, code_key, identity,
};

#[macro_use]
mod support;

use support::*;

const CHANNEL: &str = "018f47f2-a600-7ba4-a43f-f4ac61844f4f";
const LARGE_BYTES: usize = 1_100_000;

struct Admission {
    key: Secret,
    completed: Mutex<usize>,
}

every_hub_is_a_member!(Admission);

impl AdmissionPort for Admission {
    fn admit(&self, attempt: AdmissionAttempt) -> NetFuture<'_, Option<AdmissionGrant>> {
        Box::pin(async move {
            if !attempt.proof_valid(&self.key)? {
                return Ok(None);
            }
            Ok(Some(AdmissionGrant {
                channel_id: CHANNEL.to_owned(),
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
    let outgoing = OutgoingJoin::new(completion.key.clone());
    let request = rust_joiner.begin(
        &outgoing,
        &join_peer(&first)?,
        JoinLeader {
            id: "rust-leader".into(),
            label: "Rust leader".into(),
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
    let gate = join_response
        .gate
        .ok_or_else(|| std::io::Error::other("no gate"))?;
    third.send_gated(&join_response.frame, gate).await?;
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
    assert!(join_response.frame.get("version").is_none());
    let gate = join_response
        .gate
        .ok_or_else(|| std::io::Error::other("no gate"))?;
    fourth.send_gated(&join_response.frame, gate).await?;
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
