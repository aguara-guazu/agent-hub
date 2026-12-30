//! The sync engine against the channel log of a real 1.0.2 hub over the local network: gaps in
//! either log, reconnections and a hub that comes back with an older copy of its log.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hub_contracts::Secret;
use hub_js::JsValue;
use hub_net::{
    AdmissionAttempt, AdmissionGrant, AdmissionPort, CommitEvent, CommitResult, ExchangePort,
    Identity, JoinAccepted, JoinCoordinator, JoinLeader, JoinPeer, JoinResult, ManagedNetwork,
    MemberPort, MemberRecord, ModuleState, NetError, NetFuture, NetworkConfig, NetworkTopic,
    OutgoingJoin, PeerSession, PeeroxideFactory, PositionRow, StoredEvent, SyncEngine, SyncStore,
    TopicGroups, authenticate_connection, channel_topic, code_key, identity, rendezvous_topic,
    sign,
};

#[macro_use]
mod support;

use support::*;

const WAIT: Duration = Duration::from_secs(90);

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, NetError> {
    mutex
        .lock()
        .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))
}

/// Keeps nothing: the channel and its members are already known to the test.
struct Joiner;

every_hub_is_a_member!(Joiner);

impl AdmissionPort for Joiner {
    fn admit(&self, _attempt: AdmissionAttempt) -> NetFuture<'_, Option<AdmissionGrant>> {
        Box::pin(async { Ok(None) })
    }

    fn complete(&self, _accepted: JoinAccepted) -> NetFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// The channel log of the Rust hub.
struct Log {
    local: String,
    channel: String,
    members: Mutex<Vec<MemberRecord>>,
    rows: Mutex<Vec<StoredEvent>>,
}

impl Log {
    fn append(&self, envelope: JsValue) -> Result<u64, NetError> {
        let mut rows = lock(&self.rows)?;
        let seq = rows.last().map_or(0, |row| row.seq) + 1;
        rows.push(StoredEvent { seq, envelope });
        Ok(seq)
    }

    fn ids(&self) -> Result<BTreeSet<String>, NetError> {
        Ok(lock(&self.rows)?
            .iter()
            .filter_map(|row| text_field(&row.envelope, "id"))
            .collect())
    }

    fn of_signer(&self, signer: &str) -> Result<Vec<String>, NetError> {
        Ok(lock(&self.rows)?
            .iter()
            .filter(|row| text_field(&row.envelope, "origin_hub_id").as_deref() == Some(signer))
            .filter_map(|row| text_field(&row.envelope, "id"))
            .collect())
    }

    fn forget(&self, ids: &[String]) -> Result<(), NetError> {
        lock(&self.rows)?
            .retain(|row| text_field(&row.envelope, "id").is_none_or(|id| !ids.contains(&id)));
        Ok(())
    }
}

impl MemberPort for Log {
    fn local_hub_id(&self) -> NetFuture<'_, String> {
        Box::pin(async { Ok(self.local.clone()) })
    }

    fn is_member<'a>(&'a self, channel_id: &'a str, hub_id: &'a str) -> NetFuture<'a, bool> {
        Box::pin(async move {
            Ok(channel_id == self.channel
                && lock(&self.members)?
                    .iter()
                    .any(|member| member.identity.id == hub_id && !member.removed))
        })
    }

    fn member_channels(&self) -> NetFuture<'_, Vec<String>> {
        Box::pin(async { Ok(vec![self.channel.clone()]) })
    }

    fn member<'a>(
        &'a self,
        _channel_id: &'a str,
        hub_id: &'a str,
    ) -> NetFuture<'a, Option<MemberRecord>> {
        Box::pin(async move {
            Ok(lock(&self.members)?
                .iter()
                .find(|member| member.identity.id == hub_id)
                .cloned())
        })
    }

    fn channel_creator<'a>(&'a self, _channel_id: &'a str) -> NetFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

impl SyncStore for Log {
    fn last_sequence<'a>(&'a self, _channel_id: &'a str) -> NetFuture<'a, u64> {
        Box::pin(async { Ok(lock(&self.rows)?.last().map_or(0, |row| row.seq)) })
    }

    fn page<'a>(
        &'a self,
        _channel_id: &'a str,
        after: u64,
        limit: usize,
    ) -> NetFuture<'a, Vec<StoredEvent>> {
        Box::pin(async move {
            Ok(lock(&self.rows)?
                .iter()
                .filter(|row| row.seq > after)
                .take(limit)
                .cloned()
                .collect())
        })
    }

    fn is_voided(&self, _seq: u64) -> NetFuture<'_, bool> {
        Box::pin(async { Ok(false) })
    }

    fn position_rows<'a>(&'a self, _channel_id: &'a str) -> NetFuture<'a, Vec<PositionRow>> {
        Box::pin(async {
            Ok(lock(&self.rows)?
                .iter()
                .map(|row| PositionRow {
                    id: text_field(&row.envelope, "id").unwrap_or_default(),
                    signer: text_field(&row.envelope, "origin_hub_id").unwrap_or_default(),
                    origin_seq: number_field(&row.envelope, "origin_seq").map(|seq| seq as u64),
                })
                .collect())
        })
    }

    fn has_event<'a>(&'a self, id: &'a str) -> NetFuture<'a, bool> {
        Box::pin(async move { Ok(self.ids()?.contains(id)) })
    }

    fn commit_event(&self, command: CommitEvent) -> NetFuture<'_, CommitResult> {
        Box::pin(async move {
            let local_seq = self.append(command.envelope.value)?;
            Ok(CommitResult {
                stored: true,
                local_seq: Some(local_seq),
            })
        })
    }
}

/// What the Rust hub tells a peer that asks for it again; it replicates no shared projects.
struct Exchange<'a> {
    session: &'a PeerSession,
    engine: &'a SyncEngine<Log>,
    connection: u64,
    asked: &'a AtomicUsize,
}

impl ExchangePort for Exchange<'_> {
    fn offer_again(&self) -> NetFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn exchange(&self) -> NetFuture<'_, ()> {
        Box::pin(async {
            let peer = self.session.sync_peer();
            for reply in self.engine.exchange(self.connection, &peer).await? {
                reply.send(self.session).await?;
            }
            self.asked.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
    }
}

/// A presence event signed by the Rust hub, as 1.0.2 verifies it before storing it.
fn presence(who: &Identity, channel: &str) -> Result<JsValue, NetError> {
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = command(vec![
        ("id", text("rust-leader")),
        ("label", text("Rust leader")),
        ("cli_kind", text("claude_code")),
        ("role", text("leader")),
    ]);
    let payload = command(vec![
        ("type", text("presence")),
        (
            "presence",
            command(vec![
                ("session", session),
                ("state", text("online")),
                ("occurred_at", text(&at)),
            ]),
        ),
    ]);
    let mut envelope = command(vec![
        ("version", JsValue::Number(1.0)),
        ("channel_id", text(channel)),
        ("origin_agent_id", text("rust-leader")),
        ("kind", text("presence")),
        ("occurred_at", text(&at)),
        ("payload", payload),
        ("id", text(&uuid::Uuid::new_v4().to_string())),
        ("origin_hub_id", text(&who.public().id)),
        ("origin_peer_public_key", text(&who.public().signing)),
    ]);
    let signature = sign(&envelope, who)?;
    if let JsValue::Object(entries) = &mut envelope {
        entries.push(("signature".into(), text(&signature)));
    }
    Ok(envelope)
}

fn publish(log: &Log, who: &Identity, count: usize) -> Result<(), NetError> {
    for _ in 0..count {
        log.append(presence(who, &log.channel)?)?;
    }
    Ok(())
}

fn topic_bytes(topic: &str) -> TestResult<[u8; 32]> {
    hex::decode(topic)?
        .try_into()
        .map_err(|_| std::io::Error::other("topic length").into())
}

fn groups(topic: [u8; 32]) -> TopicGroups {
    TopicGroups {
        shared_projects: Vec::new(),
        interhub: vec![NetworkTopic {
            topic,
            server: true,
            client: true,
        }],
    }
}

/// Sharing on with Agents off: the inter-hub topics stay.
const ON: ModuleState = ModuleState {
    sharing: true,
    agents: false,
};
const OFF: ModuleState = ModuleState {
    sharing: false,
    agents: false,
};

/// Turns Sharing on and waits for the connection of the other hub.
async fn connect(
    managed: &mut ManagedNetwork<PeeroxideFactory>,
    topic: [u8; 32],
    who: &Identity,
) -> TestResult<PeerSession> {
    managed.apply(ON, &groups(topic)).await?;
    for _ in 0..18 {
        let driver = managed
            .driver_mut()
            .ok_or_else(|| std::io::Error::other("network is off"))?;
        let waited = tokio::time::timeout(Duration::from_secs(5), driver.next_connection()).await;
        if let Ok(connection) = waited {
            let connection = connection.ok_or_else(|| std::io::Error::other("network stopped"))?;
            let local = driver.public_key();
            return Ok(authenticate_connection(connection, who, local, &[]).await?);
        }
        managed.apply(ON, &TopicGroups::default()).await?;
        managed.apply(ON, &groups(topic)).await?;
    }
    Err(std::io::Error::other("no connection").into())
}

async fn disconnect(
    managed: &mut ManagedNetwork<PeeroxideFactory>,
    session: PeerSession,
    engine: &SyncEngine<Log>,
    connection: u64,
) -> TestResult {
    session.close().await;
    engine.disconnected(connection);
    managed.apply(OFF, &TopicGroups::default()).await?;
    assert!(!managed.running());
    Ok(())
}

async fn node_ids(node: &mut JsonProcess, channel: &str) -> TestResult<BTreeSet<String>> {
    let reply = node
        .command(node_command("log", vec![("channel_id", text(channel))]))
        .await?;
    let Some(JsValue::Array(rows)) = reply.get("rows") else {
        return Err(std::io::Error::other("log missing").into());
    };
    Ok(rows
        .iter()
        .filter_map(|row| text_field(row, "id"))
        .collect())
}

async fn node_forget(node: &mut JsonProcess, ids: &[String]) -> TestResult {
    let ids = JsValue::Array(ids.iter().map(|id| text(id)).collect());
    node.command(node_command("forget", vec![("ids", ids)]))
        .await?;
    Ok(())
}

const QUIET: Duration = Duration::from_millis(300);

/// The Rust end of the connection, with the `positions_request` answered on it.
struct Replica<'a> {
    engine: &'a SyncEngine<Log>,
    log: &'a Arc<Log>,
    connection: u64,
    asked: AtomicUsize,
}

impl<'a> Replica<'a> {
    fn new(engine: &'a SyncEngine<Log>, log: &'a Arc<Log>, connection: u64) -> Self {
        Self {
            engine,
            log,
            connection,
            asked: AtomicUsize::new(0),
        }
    }

    /// Handles the frames that arrive until the connection stays quiet for `quiet`.
    async fn receive(&self, session: &mut PeerSession, quiet: Duration) -> TestResult {
        let peer = session.sync_peer();
        while let Ok(frame) = tokio::time::timeout(quiet, session.next_frame()).await {
            let frame = frame?.ok_or_else(|| std::io::Error::other("peer closed"))?;
            match text_field(&frame.value, "type").as_deref() {
                Some("positions_request") => {
                    let port = Exchange {
                        session,
                        engine: self.engine,
                        connection: self.connection,
                        asked: &self.asked,
                    };
                    session
                        .answer_positions_request(&frame.value, &port)
                        .await?;
                }
                Some("ih_have" | "ih_pull" | "ih_page") => {
                    let outcome = self
                        .engine
                        .handle(self.connection, &peer, (*frame).clone())
                        .await?;
                    assert!(outcome.rejected.is_empty(), "{:?}", outcome.rejected);
                    assert!(outcome.interrupted.is_none(), "{:?}", outcome.interrupted);
                    for reply in outcome.replies {
                        reply.send(session).await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Carries the frames of both hubs until their logs hold the same events.
    async fn converge(
        &self,
        node: &mut JsonProcess,
        session: &mut PeerSession,
    ) -> TestResult<BTreeSet<String>> {
        let peer = session.sync_peer();
        let started = tokio::time::Instant::now();
        while started.elapsed() < WAIT {
            node.command(node_command("tick", Vec::new())).await?;
            for reply in self.engine.tick(self.connection, &peer).await? {
                reply.send(session).await?;
            }
            self.receive(session, QUIET).await?;
            let held = self.log.ids()?;
            if held == node_ids(node, &self.log.channel).await? {
                return Ok(held);
            }
        }
        Err(std::io::Error::other(format!(
            "logs differ: rust {:?}, node {:?}",
            self.log.ids()?,
            node_ids(node, &self.log.channel).await?
        ))
        .into())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gaps_and_older_copies_are_repaired_with_a_real_1_0_2_hub() -> TestResult {
    let fixture = build_fixture().await?;
    let (mut dht, port) = bootstrap(&fixture).await?;
    let mut node = stack(&fixture, port).await?;
    let created = node
        .command(node_command("create_channel", Vec::new()))
        .await?;
    let channel = text_field(&created, "channel_id").unwrap_or_default();
    let code = Secret::new(text_field(&created, "code").unwrap_or_default());

    let who = identity(Some(Secret::new("CQkJ".repeat(10) + "CQk")), "Rust member")?;
    let rust_hub = who.public().id.clone();
    let mut managed = ManagedNetwork::new(
        PeeroxideFactory,
        NetworkConfig {
            bootstrap: vec![format!("127.0.0.1:{port}")],
            bind_host: "127.0.0.1".to_owned(),
            max_peers: 8,
        },
    );
    let rendezvous = topic_bytes(&rendezvous_topic(&code))?;
    let topic = topic_bytes(&channel_topic(&channel))?;

    let mut session = connect(&mut managed, rendezvous, &who).await?;
    assert!(session.positions);
    assert!(session.projects.is_empty());
    let node_hub = session.identity.id.clone();
    let join_peer = JoinPeer {
        identity: session.identity.clone(),
        local_hub_id: rust_hub.clone(),
        local_noise: session.local_noise.clone(),
        remote_noise: session.remote_noise.clone(),
    };
    let joiner = JoinCoordinator::new(Arc::new(Joiner));
    let outgoing = OutgoingJoin::new(code_key(&code));
    let request = joiner.begin(
        &outgoing,
        &join_peer,
        JoinLeader {
            id: "rust-leader".into(),
            label: "Rust leader".into(),
        },
        &uuid::Uuid::new_v4().to_string(),
        &"N".repeat(43),
        chrono::Utc::now().timestamp_millis(),
    )?;
    session.send_join(&rendezvous, &request).await?;
    let (answer, bytes) = tokio::time::timeout(WAIT, async {
        loop {
            let frame = session
                .next_frame()
                .await?
                .ok_or_else(|| std::io::Error::other("peer closed before the join"))?;
            if text_field(&frame.value, "type").as_deref() == Some("ih_join_result") {
                return TestResult::Ok((frame.value.clone(), frame.bytes));
            }
        }
    })
    .await??;
    let now = chrono::Utc::now().timestamp_millis();
    assert_eq!(
        joiner
            .handle_result(&join_peer, &answer, bytes, now)
            .await?,
        JoinResult::Accepted { legacy: false }
    );

    let mut local = who.public().clone();
    local.name = "Rust member".to_owned();
    let log = Arc::new(Log {
        local: rust_hub.clone(),
        channel: channel.clone(),
        members: Mutex::new(
            [session.identity.clone(), local]
                .map(|identity| MemberRecord {
                    identity,
                    removed: false,
                })
                .into(),
        ),
        rows: Mutex::default(),
    });
    let engine = SyncEngine::new(Arc::clone(&log));

    // Both logs complete.
    publish(&log, &who, 5)?;
    let all = Replica::new(&engine, &log, 1)
        .converge(&mut node, &mut session)
        .await?;
    assert_eq!(log.of_signer(&rust_hub)?.len(), 5);
    assert!(!log.of_signer(&node_hub)?.is_empty());

    // Agents on and off again: the connection and the replication go on.
    for agents in [true, false] {
        let state = ModuleState {
            sharing: true,
            agents,
        };
        managed.apply(state, &groups(topic)).await?;
        publish(&log, &who, 1)?;
        Replica::new(&engine, &log, 1)
            .converge(&mut node, &mut session)
            .await?;
    }

    // A hole in the middle of the 1.0.2 log: its head does not move, and it keeps its cursor.
    let holes = vec![log.of_signer(&rust_hub)?[2].clone()];
    node.command(toggle(false)).await?;
    disconnect(&mut managed, session, &engine, 1).await?;
    node_forget(&mut node, &holes).await?;
    assert!(!node_ids(&mut node, &channel).await?.contains(&holes[0]));
    node.command(toggle(true)).await?;
    let mut session = connect(&mut managed, topic, &who).await?;
    let repaired = Replica::new(&engine, &log, 2)
        .converge(&mut node, &mut session)
        .await?;
    assert!(repaired.is_superset(&all));

    // A hole in the Rust log, below its head, while the engine keeps its cursor.
    let holes = vec![
        log.of_signer(&node_hub)?[0].clone(),
        log.of_signer(&rust_hub)?[1].clone(),
    ];
    disconnect(&mut managed, session, &engine, 2).await?;
    log.forget(&holes)?;
    let mut session = connect(&mut managed, topic, &who).await?;
    let repaired = Replica::new(&engine, &log, 3)
        .converge(&mut node, &mut session)
        .await?;
    assert!(holes.iter().all(|id| repaired.contains(id)));

    // The Rust hub starts again from an older copy and writes more than it had lost, so that its
    // head passes the cursor 1.0.2 keeps for it.
    let lost = log.of_signer(&rust_hub)?.split_off(3);
    disconnect(&mut managed, session, &engine, 3).await?;
    log.forget(&lost)?;
    let engine = SyncEngine::new(Arc::clone(&log));
    let before = log.ids()?;
    publish(&log, &who, lost.len() + 3)?;
    let written: Vec<String> = log.ids()?.difference(&before).cloned().collect();
    let mut session = connect(&mut managed, topic, &who).await?;
    let repaired = Replica::new(&engine, &log, 1)
        .converge(&mut node, &mut session)
        .await?;
    assert!(lost.iter().chain(&written).all(|id| repaired.contains(id)));

    // The 1.0.2 hub comes back with an older copy of its log and takes its restore steps.
    let held: Vec<String> = node_ids(&mut node, &channel).await?.into_iter().collect();
    let lost = held[2..].to_vec();
    node.command(toggle(false)).await?;
    disconnect(&mut managed, session, &engine, 1).await?;
    node_forget(&mut node, &lost).await?;
    node.command(node_command("reset_cursors", Vec::new()))
        .await?;
    node.command(toggle(true)).await?;
    let mut session = connect(&mut managed, topic, &who).await?;
    let repaired = Replica::new(&engine, &log, 4)
        .converge(&mut node, &mut session)
        .await?;
    assert!(lost.iter().all(|id| repaired.contains(id)));

    // A hole on a live connection: 1.0.2 only compares positions again after asking with
    // `positions_request`, and the answer has its own deadline there.
    let holes = vec![log.of_signer(&rust_hub)?[0].clone()];
    let replica = Replica::new(&engine, &log, 4);
    // 1.0.2 does not look for holes again if a page it asked for before arrives during the
    // exchange, so nothing may be in course here.
    replica
        .receive(&mut session, Duration::from_secs(2))
        .await?;
    node_forget(&mut node, &holes).await?;
    let pending = node.send(node_command("reconcile", Vec::new())).await?;
    let started = tokio::time::Instant::now();
    while replica.asked.load(Ordering::Acquire) == 0 {
        assert!(started.elapsed() < WAIT, "1.0.2 did not ask");
        replica.receive(&mut session, QUIET).await?;
    }
    let reply = node.reply(pending).await?;
    assert_eq!(number_field(&reply, "online"), Some(1.0));
    // Neither hub runs a cycle here: the hole closes with what `exchange` sends.
    while !node_ids(&mut node, &channel).await?.contains(&holes[0]) {
        assert!(started.elapsed() < WAIT, "the hole is still there");
        replica.receive(&mut session, QUIET).await?;
    }
    let reply = node.command(node_command("peers", Vec::new())).await?;
    assert_eq!(number_field(&reply, "count"), Some(1.0));
    assert!(!session.closed());

    // The Rust hub is restored while a page it asked for is still to be applied. 1.0.2 announces
    // the event it takes from Rust, and Rust asks for what follows its cursor.
    publish(&log, &who, 1)?;
    let peer = session.sync_peer();
    for reply in engine.tick(4, &peer).await? {
        reply.send(&session).await?;
    }
    let held = loop {
        let frame = tokio::time::timeout(WAIT, session.next_frame())
            .await??
            .ok_or_else(|| std::io::Error::other("peer closed"))?;
        match text_field(&frame.value, "type").as_deref() {
            Some("ih_page") => break (*frame).clone(),
            Some("ih_have" | "ih_pull") => {
                let outcome = engine.handle(4, &peer, (*frame).clone()).await?;
                for reply in outcome.replies {
                    reply.send(&session).await?;
                }
            }
            _ => {}
        }
    };
    let holes = vec![log.of_signer(&node_hub)?[0].clone()];
    log.forget(&holes)?;
    engine.reset_cursors();
    for reply in engine.exchange(4, &peer).await? {
        reply.send(&session).await?;
    }
    for reply in engine.handle(4, &peer, held).await?.replies {
        reply.send(&session).await?;
    }
    session
        .send(&command(vec![
            ("type", text("positions_request")),
            ("request", text(&uuid::Uuid::new_v4().to_string())),
        ]))
        .await?;
    let started = tokio::time::Instant::now();
    while !log.ids()?.contains(&holes[0]) {
        assert!(started.elapsed() < WAIT, "the Rust log keeps its hole");
        replica.receive(&mut session, QUIET).await?;
    }

    disconnect(&mut managed, session, &engine, 4).await?;
    managed.stop().await?;
    node.kill().await;
    dht.kill().await;
    Ok(())
}
