//! Project offers, frame limits and retries against the real 1.0.1 inter-hub transport.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::JsValue;
use hub_net::{
    AdmissionAttempt, AdmissionGrant, AdmissionPort, HubNetwork, Identity, JoinAccepted,
    JoinCoordinator, JoinLeader, JoinPeer, JoinResult, JoinSchedule, JoinStep, ManagedNetwork,
    ModuleState, NetError, NetFuture, NetworkConfig, NetworkTopic, OfferAnswer, OfferCoordinator,
    OfferOutcome, OfferPort, OfferStatus, OfferTarget, OutgoingJoin, PeerSession, PeeroxideFactory,
    ProjectOffer, TopicGroups, authenticate_connection, channel_topic, check_frame, digest,
    frame_limit, identity, offer_answered_retry_at_ms, offer_retry_at_ms, rendezvous_topic, sign,
};

mod support;

use support::*;

const WAIT: Duration = Duration::from_secs(90);
const REJECTED: &str = "La oferta de proyecto no corresponde a este canal.";

#[derive(Default)]
struct Admission {
    key: Mutex<Option<Secret>>,
    accepted: Mutex<Vec<JoinAccepted>>,
    roster: Mutex<Option<Roster>>,
}

struct Roster {
    identity: Identity,
    channel_id: String,
}

impl AdmissionPort for Admission {
    fn admit(&self, attempt: AdmissionAttempt) -> NetFuture<'_, Option<AdmissionGrant>> {
        Box::pin(async move {
            let Some(key) = lock(&self.key)?.clone() else {
                return Ok(None);
            };
            if !attempt.proof_valid(&key)? {
                return Ok(None);
            }
            let roster = lock(&self.roster)?;
            let roster = match roster.as_ref() {
                Some(channel) => signed_roster(channel, &attempt)?,
                None => command(vec![("version", JsValue::Number(1.0))]),
            };
            Ok(Some(AdmissionGrant {
                key,
                roster,
                project: (attempt.protocol == 2).then(|| command(vec![("status", text("none"))])),
            }))
        })
    }

    fn complete(&self, accepted: JoinAccepted) -> NetFuture<'_, ()> {
        Box::pin(async move {
            lock(&self.accepted)?.push(accepted);
            Ok(())
        })
    }
}

fn signed_roster(channel: &Roster, attempt: &AdmissionAttempt) -> Result<JsValue, NetError> {
    let creator = channel.identity.public();
    let at = "2026-01-01T00:00:00.000Z";
    let member = |peer: &InterhubPeerIdentity, session: JsValue, label: JsValue| {
        command(vec![
            ("hub_id", text(&peer.id)),
            ("peer_identity", public(peer)),
            ("leader_session_id", session),
            ("leader_label", label),
            ("joined_at", text(at)),
        ])
    };
    let mut roster = command(vec![
        ("version", JsValue::Number(1.0)),
        (
            "channel",
            command(vec![
                ("id", text(&channel.channel_id)),
                ("name", text("canal")),
                ("description", JsValue::Null),
                ("creator_hub_id", text(&creator.id)),
                ("created_at", text(at)),
            ]),
        ),
        (
            "members",
            JsValue::Array(vec![
                member(creator, text("rust-leader"), text("Rust leader")),
                member(
                    &attempt.peer,
                    JsValue::String(attempt.leader.id.clone()),
                    JsValue::String(attempt.leader.label.clone()),
                ),
            ]),
        ),
        ("issued_at", text(at)),
    ]);
    let signature = sign(&roster, &channel.identity)?;
    if let JsValue::Object(entries) = &mut roster {
        entries.push(("signature".into(), text(&signature)));
    }
    Ok(roster)
}

struct Offers {
    local: String,
    members: Mutex<HashSet<(String, String)>>,
    creator: Mutex<Option<String>>,
    queued: Mutex<Vec<(OfferTarget, ProjectOffer)>>,
    answers: Mutex<Vec<OfferAnswer>>,
    outcome: Mutex<OfferStatus>,
    offered: Mutex<Vec<ProjectOffer>>,
}

impl Offers {
    fn new(local: &str) -> Arc<Self> {
        Arc::new(Self {
            local: local.to_owned(),
            members: Mutex::default(),
            creator: Mutex::default(),
            queued: Mutex::default(),
            answers: Mutex::default(),
            outcome: Mutex::new(OfferStatus::Accepted),
            offered: Mutex::default(),
        })
    }
}

impl OfferPort for Offers {
    fn local_hub_id(&self) -> NetFuture<'_, String> {
        Box::pin(async move { Ok(self.local.clone()) })
    }

    fn is_member<'a>(&'a self, channel_id: &'a str, hub_id: &'a str) -> NetFuture<'a, bool> {
        Box::pin(async move {
            Ok(lock(&self.members)?.contains(&(channel_id.to_owned(), hub_id.to_owned())))
        })
    }

    fn channel_creator<'a>(&'a self, _channel_id: &'a str) -> NetFuture<'a, Option<String>> {
        Box::pin(async move { Ok(lock(&self.creator)?.clone()) })
    }

    fn pending_offers(&self, _now_ms: i64) -> NetFuture<'_, Vec<OfferTarget>> {
        Box::pin(async move {
            Ok(lock(&self.queued)?
                .iter()
                .map(|(target, _)| target.clone())
                .collect())
        })
    }

    fn build_offer<'a>(
        &'a self,
        target: &'a OfferTarget,
        _now_ms: i64,
    ) -> NetFuture<'a, Option<ProjectOffer>> {
        Box::pin(async move {
            let mut queued = lock(&self.queued)?;
            Ok(queued
                .iter()
                .position(|(candidate, _)| candidate == target)
                .map(|index| queued.remove(index).1))
        })
    }

    fn record_offer_result(&self, answer: OfferAnswer, _now_ms: i64) -> NetFuture<'_, ()> {
        Box::pin(async move {
            lock(&self.answers)?.push(answer);
            Ok(())
        })
    }

    fn accept_offer(
        &self,
        offer: ProjectOffer,
        _creator: InterhubPeerIdentity,
    ) -> NetFuture<'_, OfferOutcome> {
        Box::pin(async move {
            lock(&self.offered)?.push(offer);
            Ok(OfferOutcome {
                status: *lock(&self.outcome)?,
                message: None,
            })
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, NetError> {
    mutex
        .lock()
        .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))
}

fn public(identity: &InterhubPeerIdentity) -> JsValue {
    command(vec![
        ("id", text(&identity.id)),
        ("signing", text(&identity.signing)),
        ("encryption", text(&identity.encryption)),
        ("name", text(&identity.name)),
    ])
}

fn hub(seed: &str, name: &str) -> Result<Identity, NetError> {
    identity(Some(Secret::new(seed.repeat(10) + "CQk")), name)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn topic_bytes(topic: &str) -> TestResult<[u8; 32]> {
    hex::decode(topic)?
        .try_into()
        .map_err(|_| std::io::Error::other("topic length").into())
}

struct Link {
    network: HubNetwork,
    session: PeerSession,
}

fn wanted(topics: &[[u8; 32]]) -> Vec<NetworkTopic> {
    topics
        .iter()
        .map(|topic| NetworkTopic {
            topic: *topic,
            server: true,
            client: true,
        })
        .collect()
}

async fn network(bootstrap: u16, topics: &[[u8; 32]]) -> TestResult<HubNetwork> {
    let mut network = HubNetwork::start(NetworkConfig {
        bootstrap: vec![format!("127.0.0.1:{bootstrap}")],
        bind_host: "127.0.0.1".to_owned(),
        max_peers: 8,
    })
    .await?;
    network.reconcile_topics(&wanted(topics)).await?;
    Ok(network)
}

/// Waits for the first authenticated connection, looking the topics up again while none arrives:
/// the other hub may announce them after the first lookup.
async fn link(bootstrap: u16, topics: &[[u8; 32]], who: &Identity) -> TestResult<Link> {
    let mut running = network(bootstrap, topics).await?;
    for _ in 0..18 {
        let waited = tokio::time::timeout(Duration::from_secs(5), running.next_connection()).await;
        if let Ok(connection) = waited {
            let connection = connection.ok_or_else(|| std::io::Error::other("network stopped"))?;
            let session =
                authenticate_connection(connection, who, running.public_key(), &[]).await?;
            return Ok(Link {
                network: running,
                session,
            });
        }
        running.reconcile_topics(&[]).await?;
        running.reconcile_topics(&wanted(topics)).await?;
    }
    Err(std::io::Error::other("no connection").into())
}

async fn accept(mut network: HubNetwork, who: &Identity) -> TestResult<Link> {
    let connection = tokio::time::timeout(WAIT, network.next_connection())
        .await?
        .ok_or_else(|| std::io::Error::other("network stopped before connection"))?;
    let session = authenticate_connection(connection, who, network.public_key(), &[]).await?;
    Ok(Link { network, session })
}

/// `link` over the network the module switches start and stop.
async fn managed_link(
    managed: &mut ManagedNetwork<PeeroxideFactory>,
    groups: &TopicGroups,
    who: &Identity,
) -> TestResult<PeerSession> {
    let on = ModuleState {
        sharing: true,
        agents: true,
    };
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
        managed.apply(on, &TopicGroups::default()).await?;
        managed.apply(on, groups).await?;
    }
    Err(std::io::Error::other("no connection").into())
}

/// Next frame of `kind`, skipping the announcements 1.0.1 sends on its own.
async fn next_of(session: &mut PeerSession, kind: &str) -> TestResult<(JsValue, usize)> {
    tokio::time::timeout(WAIT, async {
        loop {
            let frame = session
                .next_frame()
                .await?
                .ok_or_else(|| std::io::Error::other("peer closed while waiting"))?;
            if text_field(&frame.value, "type").as_deref() == Some(kind) {
                return Ok((frame.value.clone(), frame.bytes));
            }
        }
    })
    .await?
}

/// `true` when no offer arrives during the window.
async fn no_offer(session: &mut PeerSession) -> bool {
    tokio::time::timeout(Duration::from_secs(2), next_of(session, "ih_project_offer"))
        .await
        .is_err()
}

fn join_peer(session: &PeerSession, local: &Identity) -> JoinPeer {
    JoinPeer {
        identity: session.identity.clone(),
        local_hub_id: local.public().id.clone(),
        local_noise: session.local_noise.clone(),
        remote_noise: session.remote_noise.clone(),
    }
}

async fn join(
    coordinator: &JoinCoordinator<Admission>,
    session: &mut PeerSession,
    who: &Identity,
    topic: &[u8; 32],
    key: &Secret,
) -> TestResult<JoinResult> {
    let peer = join_peer(session, who);
    let outgoing = OutgoingJoin::new(key.clone());
    let request = coordinator.begin(
        &outgoing,
        &peer,
        JoinLeader {
            id: "rust-leader".into(),
            label: "Rust leader".into(),
        },
        &uuid(),
        &"N".repeat(43),
        now(),
    )?;
    session.send_join(topic, &request).await?;
    let (frame, bytes) = next_of(session, "ih_join_result").await?;
    Ok(coordinator
        .handle_result(&peer, &frame, bytes, now())
        .await?)
}

struct Member {
    status: Option<String>,
    attempts: f64,
    wait_ms: Option<i64>,
    next_at: Option<i64>,
}

fn node_command(name: &str, fields: Vec<(&str, JsValue)>) -> JsValue {
    let mut all = vec![("cmd", text(name))];
    all.extend(fields);
    command(all)
}

fn of_member(name: &str, channel: &str, hub: &str) -> JsValue {
    node_command(
        name,
        vec![("channel_id", text(channel)), ("hub_id", text(hub))],
    )
}

async fn member(node: &mut JsonProcess, channel: &str, hub: &str) -> TestResult<Member> {
    let reply = node.command(of_member("member", channel, hub)).await?;
    let row = reply
        .get("row")
        .ok_or_else(|| std::io::Error::other("member missing"))?;
    let time = |key: &str| text_field(row, key).and_then(|value| hub_js::parse_date(&value));
    let next_at = time("next_at");
    Ok(Member {
        status: text_field(row, "status"),
        attempts: number_field(row, "attempts").unwrap_or(-1.0),
        wait_ms: next_at.zip(time("at")).map(|(next, at)| next - at),
        next_at,
    })
}

async fn member_with(
    node: &mut JsonProcess,
    channel: &str,
    hub: &str,
    status: &str,
) -> TestResult<Member> {
    for _ in 0..100 {
        let row = member(node, channel, hub).await?;
        if row.status.as_deref() == Some(status) {
            return Ok(row);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(std::io::Error::other(format!("member never reached {status}")).into())
}

async fn stack(fixture: &Fixture, bootstrap: u16) -> TestResult<JsonProcess> {
    let data = fixture.path("data");
    std::fs::create_dir_all(&data)?;
    let mut command = tokio::process::Command::new("node");
    command
        .arg(fixture.path("node/stack.mjs"))
        .arg(bootstrap.to_string())
        .arg(&data)
        .env("HOME", &data);
    let mut process = JsonProcess::spawn(command).await?;
    process.event("ready").await?;
    Ok(process)
}

fn toggle(on: bool) -> JsValue {
    node_command("sharing", vec![("on", JsValue::Bool(on))])
}

/// Answers the next offer as a member and returns the frame it received.
async fn answer_offer(
    offers: &OfferCoordinator<Offers>,
    session: &mut PeerSession,
    node: &mut JsonProcess,
    tamper: bool,
) -> TestResult<JsValue> {
    node.command(node_command("tick", Vec::new())).await?;
    let (frame, bytes) = next_of(session, "ih_project_offer").await?;
    let mut answer = offers
        .handle_offer(&session.identity, &frame, bytes, now())
        .await?;
    if tamper && let JsValue::Object(entries) = &mut answer {
        for (key, value) in entries.iter_mut() {
            if key.to_utf8().as_deref() == Some("policy_hash") {
                *value = text(&"0".repeat(64));
            }
        }
    }
    session.send(&answer).await?;
    Ok(frame)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offers_of_a_real_1_0_1_creator_and_their_retries() -> TestResult {
    let fixture = build_fixture().await?;
    let (mut dht, port) = bootstrap(&fixture).await?;
    let mut node = stack(&fixture, port).await?;
    let node_hub = node
        .command(node_command("identity", Vec::new()))
        .await?
        .get("identity")
        .and_then(|identity| text_field(identity, "id"))
        .ok_or_else(|| std::io::Error::other("identity missing"))?;
    let project = node
        .command(node_command("share", vec![("title", text("Proyecto"))]))
        .await?;
    let project_id = text_field(&project, "project_id").unwrap_or_default();
    let created = node
        .command(node_command(
            "create_channel",
            vec![("project_id", text(&project_id))],
        ))
        .await?;
    let channel = text_field(&created, "channel_id").unwrap_or_default();
    let code = Secret::new(text_field(&created, "code").unwrap_or_default());

    let who = hub("CQkJ", "Rust member")?;
    let rust_hub = who.public().id.clone();
    let rendezvous = topic_bytes(&rendezvous_topic(&code))?;
    let channel_bytes = topic_bytes(&channel_topic(&channel))?;
    let Link {
        network: running,
        mut session,
    } = link(port, &[rendezvous], &who).await?;

    let admission = Arc::new(Admission::default());
    let joiner = JoinCoordinator::new(Arc::clone(&admission));
    let key = hub_net::code_key(&code);
    assert_eq!(
        join(&joiner, &mut session, &who, &rendezvous, &key).await?,
        JoinResult::Accepted { legacy: false }
    );
    let transferred = lock(&admission.accepted)?
        .last()
        .and_then(|accepted| accepted.project.clone())
        .and_then(|project| text_field(&project, "status"));
    assert_eq!(transferred.as_deref(), Some("invitation"));

    let ports = Offers::new(&rust_hub);
    *lock(&ports.creator)? = Some(node_hub.clone());
    for member in [&rust_hub, &node_hub] {
        lock(&ports.members)?.insert((channel.clone(), member.clone()));
    }
    let offers = OfferCoordinator::new(Arc::clone(&ports));

    *lock(&ports.outcome)? = OfferStatus::Pending;
    answer_offer(&offers, &mut session, &mut node, false).await?;
    let row = member_with(&mut node, &channel, &rust_hub, "pending").await?;
    assert_eq!(row.attempts, 1.0);
    assert_eq!(row.wait_ms, Some(offer_retry_at_ms(0, 0)));
    assert_eq!(
        lock(&ports.offered)?
            .last()
            .map(|offer| offer.project_id.clone()),
        Some(project_id.clone())
    );

    *lock(&ports.outcome)? = OfferStatus::Rejected;
    node.command(of_member("due", &channel, &rust_hub)).await?;
    answer_offer(&offers, &mut session, &mut node, false).await?;
    let row = member_with(&mut node, &channel, &rust_hub, "rejected").await?;
    assert_eq!(row.attempts, 2.0);
    let expected = offer_answered_retry_at_ms(OfferStatus::Rejected, 0, now()).unwrap_or_default();
    assert!(row.next_at.is_some_and(|at| (expected - at).abs() < 60_000));

    node.command(of_member("due", &channel, &rust_hub)).await?;
    answer_offer(&offers, &mut session, &mut node, true).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let row = member(&mut node, &channel, &rust_hub).await?;
    assert_eq!(row.status.as_deref(), Some("sent"));
    assert_eq!(row.wait_ms, Some(offer_retry_at_ms(2, 0)));

    *lock(&ports.outcome)? = OfferStatus::Accepted;
    node.command(of_member("due", &channel, &rust_hub)).await?;
    answer_offer(&offers, &mut session, &mut node, false).await?;
    let row = member_with(&mut node, &channel, &rust_hub, "accepted").await?;
    assert_eq!((row.attempts, row.next_at), (0.0, None));
    node.command(node_command("tick", Vec::new())).await?;
    assert!(no_offer(&mut session).await);

    node.command(of_member("forget_offer", &channel, &rust_hub))
        .await?;
    node.command(of_member("remove", &channel, &rust_hub))
        .await?;
    node.command(node_command("tick", Vec::new())).await?;
    assert!(no_offer(&mut session).await);

    node.command(of_member("restore", &channel, &rust_hub))
        .await?;
    node.command(node_command("tick", Vec::new())).await?;
    let (frame, bytes) = next_of(&mut session, "ih_project_offer").await?;
    node.command(of_member("remove", &channel, &rust_hub))
        .await?;
    let late = offers
        .handle_offer(&session.identity, &frame, bytes, now())
        .await?;
    session.send(&late).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        member(&mut node, &channel, &rust_hub)
            .await?
            .status
            .as_deref(),
        Some("sent")
    );
    node.command(of_member("restore", &channel, &rust_hub))
        .await?;

    node.command(toggle(false)).await?;
    session.close().await;
    running.shutdown().await?;
    offers.reset()?;
    node.command(toggle(true)).await?;
    let Link {
        network: running,
        mut session,
    } = link(port, &[channel_bytes], &who).await?;
    node.command(of_member("forget_offer", &channel, &rust_hub))
        .await?;
    answer_offer(&offers, &mut session, &mut node, false).await?;
    member_with(&mut node, &channel, &rust_hub, "accepted").await?;
    session.close().await;
    running.shutdown().await?;

    let mut managed = ManagedNetwork::new(
        PeeroxideFactory,
        NetworkConfig {
            bootstrap: vec![format!("127.0.0.1:{port}")],
            bind_host: "127.0.0.1".to_owned(),
            max_peers: 8,
        },
    );
    let groups = TopicGroups {
        shared_projects: Vec::new(),
        interhub: wanted(&[channel_bytes]),
    };
    let state = |sharing, agents| ModuleState { sharing, agents };

    managed.apply(state(true, false), &groups).await?;
    assert!(managed.running());
    let mut session = managed_link(&mut managed, &groups, &who).await?;
    node.command(of_member("forget_offer", &channel, &rust_hub))
        .await?;
    answer_offer(&offers, &mut session, &mut node, false).await?;
    member_with(&mut node, &channel, &rust_hub, "accepted").await?;
    let stored = lock(&ports.offered)?.len();

    managed.apply(state(true, true), &groups).await?;
    node.command(node_command("tick", Vec::new())).await?;
    assert!(no_offer(&mut session).await);
    assert_eq!(lock(&ports.offered)?.len(), stored);
    session.close().await;

    managed.apply(state(false, true), &groups).await?;
    assert!(!managed.running());
    offers.reset()?;

    managed.apply(state(true, true), &groups).await?;
    let mut session = managed_link(&mut managed, &groups, &who).await?;
    node.command(of_member("forget_offer", &channel, &rust_hub))
        .await?;
    answer_offer(&offers, &mut session, &mut node, false).await?;
    member_with(&mut node, &channel, &rust_hub, "accepted").await?;
    session.close().await;
    managed.stop().await?;

    let stranger = hub("CgoK", "Rust stranger")?;
    let Link {
        network: running,
        mut session,
    } = link(port, &[rendezvous], &stranger).await?;
    let flood = JoinCoordinator::new(Arc::new(Admission::default()));
    let wrong = Secret::new("00".repeat(32));
    for _ in 0..10 {
        let refused = join(&flood, &mut session, &stranger, &rendezvous, &wrong).await?;
        assert!(matches!(refused, JoinResult::Refused { .. }));
    }
    let limited = join(&flood, &mut session, &stranger, &rendezvous, &key).await?;
    assert!(matches!(limited, JoinResult::Refused { .. }));
    session.close().await;
    running.shutdown().await?;

    node.kill().await;
    dht.kill().await;
    Ok(())
}

fn offer_for(channel: &str, node_hub: &str, made: &JsValue) -> Option<(OfferTarget, ProjectOffer)> {
    let packet = made.get("packet")?.clone();
    let JsValue::Array(policies) = packet.get("policies")? else {
        return None;
    };
    let policy_hash = digest(policies.last()?);
    Some((
        OfferTarget {
            channel_id: channel.to_owned(),
            hub_id: node_hub.to_owned(),
        },
        ProjectOffer {
            request: uuid(),
            channel_id: channel.to_owned(),
            project_id: text_field(made, "project_id")?,
            policy_hash,
            packet,
        },
    ))
}

async fn packet_for(
    node: &mut JsonProcess,
    members: [&InterhubPeerIdentity; 2],
) -> TestResult<JsValue> {
    let members = members
        .iter()
        .map(|identity| {
            command(vec![
                ("identity", public(identity)),
                ("role", text("maintainer")),
            ])
        })
        .collect();
    node.command(node_command(
        "make_packet",
        vec![("members", JsValue::Array(members))],
    ))
    .await
}

async fn has_project(node: &mut JsonProcess, project_id: &str) -> TestResult<bool> {
    let reply = node
        .command(node_command(
            "project",
            vec![("project_id", text(project_id))],
        ))
        .await?;
    Ok(matches!(reply.get("present"), Some(JsValue::Bool(true))))
}

/// Sends the queued offer behind its membership gate and returns the answer of 1.0.1.
async fn offer_to_node(
    offers: &OfferCoordinator<Offers>,
    session: &mut PeerSession,
    node: &mut JsonProcess,
) -> TestResult<JsValue> {
    node.command(node_command("folder", Vec::new())).await?;
    let node_hub = session.identity.id.clone();
    let due = offers.due(&[node_hub], now()).await?;
    let offer = due
        .first()
        .ok_or_else(|| std::io::Error::other("no offer due"))?;
    session
        .send_gated(&offer.frame, offers.gate(&offer.channel_id, &offer.hub_id))
        .await?;
    let (frame, bytes) = next_of(session, "ih_project_result").await?;
    assert!(
        offers
            .handle_result(&session.identity, &frame, bytes, now())
            .await?
    );
    Ok(frame)
}

/// Offers until an answer arrives. 1.0.1 closes its connections when an import adds a shared
/// project, and the answer can be lost with them; the retry finds the project already there.
async fn deliver(
    offers: &OfferCoordinator<Offers>,
    ports: &Offers,
    mut link_: Link,
    node: &mut JsonProcess,
    reconnect: (u16, [u8; 32], &Identity),
    offer: Option<(OfferTarget, ProjectOffer)>,
) -> TestResult<(Link, JsValue)> {
    let offer = offer.ok_or_else(|| std::io::Error::other("packet"))?;
    let mut failure = None;
    for _ in 0..3 {
        let mut attempt = offer.clone();
        attempt.1.request = uuid();
        lock(&ports.queued)?.push(attempt);
        match offer_to_node(offers, &mut link_.session, node).await {
            Ok(answer) => return Ok((link_, answer)),
            Err(error) => failure = Some(error),
        }
        link_.session.close().await;
        link_.network.shutdown().await?;
        let (bootstrap, topic, who) = reconnect;
        link_ = link(bootstrap, &[topic], who).await?;
    }
    Err(failure.unwrap_or_else(|| std::io::Error::other("no attempt").into()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_real_1_0_1_member_answers_offers_of_a_rust_creator() -> TestResult {
    let fixture = build_fixture().await?;
    let (mut dht, port) = bootstrap(&fixture).await?;
    let mut node = stack(&fixture, port).await?;

    let who = hub("CwsL", "Rust creator")?;
    let rust_hub = who.public().id.clone();
    let channel = uuid();
    let code = Secret::new("rust-channel-code-0123456789-abcdefghijklmnop");
    let rendezvous = topic_bytes(&rendezvous_topic(&code))?;
    let channel_bytes = topic_bytes(&channel_topic(&channel))?;
    let running = network(port, &[rendezvous, channel_bytes]).await?;

    let joining = node
        .send(node_command("join", vec![("code", text(code.expose()))]))
        .await?;
    let mut connected = accept(running, &who).await?;
    let admission = Arc::new(Admission::default());
    *lock(&admission.key)? = Some(hub_net::code_key(&code));
    *lock(&admission.roster)? = Some(Roster {
        identity: who.clone(),
        channel_id: channel.clone(),
    });
    let creator = JoinCoordinator::new(Arc::clone(&admission));
    let (request, bytes) = next_of(&mut connected.session, "ih_join").await?;
    let answer = creator
        .handle_request(&join_peer(&connected.session, &who), &request, bytes, now())
        .await?;
    connected.session.send(&answer).await?;
    let joined = node.reply(joining).await?;
    assert_eq!(
        text_field(&joined, "channel_id").as_deref(),
        Some(channel.as_str())
    );

    let node_identity = connected.session.identity.clone();
    let node_hub = node_identity.id.clone();
    let ports = Offers::new(&rust_hub);
    for member in [&rust_hub, &node_hub] {
        lock(&ports.members)?.insert((channel.clone(), member.clone()));
    }
    let offers = OfferCoordinator::new(Arc::clone(&ports));

    let again = (port, channel_bytes, &who);
    let wrong = packet_for(&mut node, [who.public(), &node_identity]).await?;
    let (target, mut offer) =
        offer_for(&channel, &node_hub, &wrong).ok_or_else(|| std::io::Error::other("packet"))?;
    offer.policy_hash = "0".repeat(64);
    let refused = Some((target, offer));
    let (mut connected, answer) =
        deliver(&offers, &ports, connected, &mut node, again, refused).await?;
    assert_eq!(text_field(&answer, "status").as_deref(), Some("rejected"));
    assert_eq!(text_field(&answer, "message").as_deref(), Some(REJECTED));
    let wrong_id = text_field(&wrong, "project_id").unwrap_or_default();
    assert!(!has_project(&mut node, &wrong_id).await?);

    let made = packet_for(&mut node, [who.public(), &node_identity]).await?;
    let project_id = text_field(&made, "project_id").unwrap_or_default();
    let offer = offer_for(&channel, &node_hub, &made);
    let (next, answer) = deliver(&offers, &ports, connected, &mut node, again, offer).await?;
    connected = next;
    assert_eq!(text_field(&answer, "status").as_deref(), Some("accepted"));
    assert!(has_project(&mut node, &project_id).await?);

    let removed = packet_for(&mut node, [who.public(), &node_identity]).await?;
    let removed_id = text_field(&removed, "project_id").unwrap_or_default();
    lock(&ports.queued)?.extend(offer_for(&channel, &node_hub, &removed));
    let due = offers.due(std::slice::from_ref(&node_hub), now()).await?;
    lock(&ports.members)?.remove(&(channel.clone(), node_hub.clone()));
    let queued = due
        .first()
        .ok_or_else(|| std::io::Error::other("no offer due"))?;
    // The import above may still be closing connections; the gate is asked before any write.
    let dropped = connected
        .session
        .send_gated(
            &queued.frame,
            offers.gate(&queued.channel_id, &queued.hub_id),
        )
        .await;
    assert!(matches!(dropped, Err(error) if error.status == 403 || error.status == 503));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!has_project(&mut node, &removed_id).await?);
    lock(&ports.members)?.insert((channel.clone(), node_hub.clone()));

    node.command(toggle(false)).await?;
    connected.session.close().await;
    connected.network.shutdown().await?;
    offers.reset()?;
    node.command(toggle(true)).await?;
    let connected = link(port, &[channel_bytes], &who).await?;
    let made = packet_for(&mut node, [who.public(), &node_identity]).await?;
    let again_id = text_field(&made, "project_id").unwrap_or_default();
    let offer = offer_for(&channel, &node_hub, &made);
    let (connected, answer) = deliver(&offers, &ports, connected, &mut node, again, offer).await?;
    assert_eq!(text_field(&answer, "status").as_deref(), Some("accepted"));
    assert!(has_project(&mut node, &again_id).await?);
    connected.session.close().await;
    connected.network.shutdown().await?;

    node.kill().await;
    dht.kill().await;
    Ok(())
}

#[tokio::test]
async fn bounds_and_clocks_match_the_1_0_1_constants() -> TestResult {
    let fixture = build_fixture().await?;
    let limits = hub_js::parse(&std::fs::read_to_string(fixture.path("limits.json"))?)?;
    let number = |key: &str| number_field(&limits, key).unwrap_or(-1.0) as i64;
    let Some(JsValue::Object(frames)) = limits.get("frames") else {
        return Err(std::io::Error::other("frames missing").into());
    };
    assert_eq!(frames.len(), 7);
    for (kind, limit) in frames {
        let frame = command(vec![("type", JsValue::String(kind.clone()))]);
        let Some(JsValue::Number(limit)) = Some(limit) else {
            return Err(std::io::Error::other("limit is not a number").into());
        };
        let limit = *limit as usize;
        assert_eq!(frame_limit(&frame), Some(limit));
        assert!(check_frame(&frame, limit).is_ok());
        assert!(check_frame(&frame, limit + 1).is_err());
    }
    let version_2 = command(vec![
        ("type", text("ih_join_result")),
        ("version", JsValue::Number(2.0)),
    ]);
    assert_eq!(frame_limit(&version_2), Some(hub_net::MAX_FRAME));
    assert!(check_frame(&command(vec![("type", text("ih_other"))]), 1).is_err());

    let Some(JsValue::Array(redials)) = limits.get("redial_ms") else {
        return Err(std::io::Error::other("redials missing").into());
    };
    let redials = redials
        .iter()
        .map(|value| match value {
            JsValue::Number(number) => *number as i64,
            _ => 0,
        })
        .collect::<Vec<_>>();
    let mut schedule = JoinSchedule::new(0);
    let mut at = 0;
    let mut seen = Vec::new();
    let mut last = 0;
    loop {
        at += 100;
        match schedule.tick(at) {
            JoinStep::Redial => {
                seen.push(at - last);
                last = at;
            }
            JoinStep::Expired => break,
            JoinStep::Wait => {}
        }
    }
    assert_eq!(at, 90_000);
    let repeats = redials.last().copied().unwrap_or(0);
    let expected = redials
        .iter()
        .copied()
        .chain(std::iter::repeat(repeats))
        .take(seen.len())
        .collect::<Vec<_>>();
    assert_eq!(seen, expected);
    let gap = number("redial_gap_ms");
    let mut schedule = JoinSchedule::new(0);
    assert!(!schedule.redial(gap - 1));
    assert!(schedule.redial(gap));
    assert!(!schedule.redial(gap + 1));

    assert_eq!(number("answer_ms"), 5_000);
    assert_eq!(
        number("offer_backoff_max_ms"),
        hub_net::OFFER_BACKOFF_MAX_MS
    );
    let waits = (0..11)
        .map(|attempts| offer_retry_at_ms(attempts, 0) / 1_000)
        .collect::<Vec<_>>();
    assert_eq!(
        waits,
        [15, 30, 60, 120, 240, 480, 960, 1_920, 3_600, 3_600, 3_600]
    );

    let per_minute = number("attempts_per_minute") as usize;
    let per_connection = number("attempts_per_connection") as usize;
    assert_eq!(per_minute, hub_net::JOIN_ATTEMPTS_PER_MINUTE);
    assert_eq!(
        per_connection,
        hub_net::JOIN_ATTEMPTS_PER_CONNECTION as usize
    );
    let admission = Arc::new(Admission::default());
    let key = Secret::new("55".repeat(32));
    *lock(&admission.key)? = Some(key.clone());
    let creator = JoinCoordinator::new(Arc::clone(&admission));
    let joiner = JoinCoordinator::new(Arc::new(Admission::default()));
    let who = hub("DAwM", "Rust creator")?;
    let other = hub("DQ0N", "Rust joiner")?;
    let peer = |identity: &Identity, local: &Identity| JoinPeer {
        identity: identity.public().clone(),
        local_hub_id: local.public().id.clone(),
        local_noise: "1".repeat(64),
        remote_noise: "1".repeat(64),
    };
    let outgoing = OutgoingJoin::new(key.clone());
    let request = joiner.begin(
        &outgoing,
        &peer(&who, &other),
        JoinLeader {
            id: "leader".into(),
            label: "Líder".into(),
        },
        &uuid(),
        &"M".repeat(43),
        0,
    )?;
    let from = peer(&other, &who);
    let admitted = async |at: i64| -> Result<bool, NetError> {
        let answer = creator.handle_request(&from, &request, 512, at).await?;
        Ok(matches!(answer.get("ok"), Some(JsValue::Bool(true))))
    };
    for index in 0..per_minute {
        assert!(admitted(index as i64).await?);
    }
    assert!(!admitted(per_minute as i64).await?);
    for index in per_minute + 1..per_connection {
        assert!(admitted(index as i64 * 60_000).await?);
    }
    assert!(!admitted(10_000_000).await?);
    creator.disconnected(&other.public().id)?;
    assert!(admitted(20_000_000).await?);

    assert!(joiner.drop_unanswered(19_999)?.is_empty());
    assert_eq!(
        joiner.drop_unanswered(20_000)?,
        vec![who.public().id.clone()]
    );
    Ok(())
}
