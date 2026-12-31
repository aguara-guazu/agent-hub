//! Replication against the `InterhubTransport` of 1.0.2, and convergence between two hubs. Needs
//! `node` and `packages/memory/dist`.

#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsValue, stringify};
use hub_net::{
    CommitEvent, CommitResult, DecodedFrame, Identity, MemberPort, MemberRecord, NetError,
    NetFuture, PositionRow, StoredEvent, SyncEngine, SyncPeer, SyncStore, identity, sign,
};
use serde_json::Value;

fn text(value: &JsValue, key: &str) -> String {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .and_then(|found| found.to_utf8())
        .unwrap_or_default()
}

#[derive(Default)]
struct Log {
    rows: Vec<StoredEvent>,
    stored: Vec<String>,
}

struct MemoryStore {
    local: String,
    channel: String,
    members: Vec<MemberRecord>,
    voided: Vec<u64>,
    log: Mutex<Log>,
    failing: AtomicBool,
    /// Removes every hub but the local one.
    revoked: AtomicBool,
}

impl MemoryStore {
    fn new(channel: &str, local: &str, members: Vec<MemberRecord>) -> Self {
        Self {
            local: local.into(),
            channel: channel.into(),
            members,
            voided: Vec::new(),
            log: Mutex::default(),
            failing: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
        }
    }

    fn head(&self) -> u64 {
        let log = self.log.lock().unwrap();
        log.rows.iter().map(|row| row.seq).max().unwrap_or_default()
    }

    fn append(&self, envelope: JsValue) -> u64 {
        let seq = self.head() + 1;
        let row = StoredEvent { seq, envelope };
        self.log.lock().unwrap().rows.push(row);
        seq
    }

    fn ids(&self) -> Vec<String> {
        let log = self.log.lock().unwrap();
        let mut ids: Vec<String> = log
            .rows
            .iter()
            .map(|row| text(&row.envelope, "id"))
            .collect();
        ids.sort();
        ids
    }
}

impl MemberPort for MemoryStore {
    fn local_hub_id(&self) -> NetFuture<'_, String> {
        Box::pin(async { Ok(self.local.clone()) })
    }

    fn is_member<'a>(&'a self, _channel: &'a str, hub: &'a str) -> NetFuture<'a, bool> {
        Box::pin(async move {
            if hub != self.local && self.revoked.load(Ordering::Acquire) {
                return Ok(false);
            }
            Ok(self
                .members
                .iter()
                .any(|member| member.identity.id == hub && !member.removed))
        })
    }

    fn member_channels(&self) -> NetFuture<'_, Vec<String>> {
        Box::pin(async { Ok(vec![self.channel.clone()]) })
    }

    fn member<'a>(
        &'a self,
        _channel: &'a str,
        hub: &'a str,
    ) -> NetFuture<'a, Option<MemberRecord>> {
        Box::pin(async move {
            Ok(self
                .members
                .iter()
                .find(|member| member.identity.id == hub)
                .cloned())
        })
    }

    fn channel_creator<'a>(&'a self, _channel: &'a str) -> NetFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

impl SyncStore for MemoryStore {
    fn last_sequence<'a>(&'a self, _channel: &'a str) -> NetFuture<'a, u64> {
        Box::pin(async { Ok(self.head()) })
    }

    fn page<'a>(
        &'a self,
        _channel: &'a str,
        after: u64,
        limit: usize,
    ) -> NetFuture<'a, Vec<StoredEvent>> {
        Box::pin(async move {
            let log = self.log.lock().unwrap();
            Ok(log
                .rows
                .iter()
                .filter(|row| row.seq > after)
                .take(limit)
                .cloned()
                .collect())
        })
    }

    fn is_voided(&self, seq: u64) -> NetFuture<'_, bool> {
        Box::pin(async move { Ok(self.voided.contains(&seq)) })
    }

    fn position_rows<'a>(&'a self, _channel: &'a str) -> NetFuture<'a, Vec<PositionRow>> {
        Box::pin(async {
            let log = self.log.lock().unwrap();
            Ok(log
                .rows
                .iter()
                .map(|row| PositionRow {
                    id: text(&row.envelope, "id"),
                    signer: text(&row.envelope, "origin_hub_id"),
                    origin_seq: match row.envelope.get("origin_seq") {
                        Some(JsValue::Number(seq)) => Some(*seq as u64),
                        _ => None,
                    },
                })
                .collect())
        })
    }

    fn has_event<'a>(&'a self, id: &'a str) -> NetFuture<'a, bool> {
        Box::pin(async move {
            let log = self.log.lock().unwrap();
            Ok(log.rows.iter().any(|row| text(&row.envelope, "id") == id))
        })
    }

    fn commit_event(&self, command: CommitEvent) -> NetFuture<'_, CommitResult> {
        Box::pin(async move {
            if self.failing.load(Ordering::Acquire) {
                return Err(NetError::new(500, "injected", "the store failed"));
            }
            let id = command.envelope.id.clone();
            let seq = self.append(command.envelope.value);
            self.log.lock().unwrap().stored.push(id);
            Ok(CommitResult {
                stored: true,
                local_seq: Some(seq),
            })
        })
    }
}

fn frame(value: JsValue) -> DecodedFrame {
    DecodedFrame {
        bytes: stringify(&value).len(),
        value,
    }
}

fn plain(value: &JsValue) -> Value {
    serde_json::to_value(value.to_serde()).unwrap()
}

fn reference(seed: u32) -> JsValue {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/sync-reference.mjs"))
        .arg(seed.to_string())
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    let written = String::from_utf8(output.stdout).unwrap();
    assert!(
        !written.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    hub_js::parse(&written).unwrap()
}

fn list(value: &JsValue) -> &[JsValue] {
    match value {
        JsValue::Array(items) => items,
        _ => &[],
    }
}

fn number(value: &JsValue) -> u64 {
    match value {
        JsValue::Number(found) => *found as u64,
        _ => 0,
    }
}

fn identity_of(value: &JsValue) -> InterhubPeerIdentity {
    serde_json::from_value(plain(value)).unwrap()
}

/// What the engine did with one sequence, in the shape the reference reports it.
async fn replay(world: &JsValue, case: &JsValue) -> Value {
    let field = |key: &str| case.get(key).unwrap();
    let members = list(world.get("members").unwrap())
        .iter()
        .map(|member| MemberRecord {
            identity: identity_of(member.get("identity").unwrap()),
            removed: member.get("removed") == Some(&JsValue::Bool(true)),
        })
        .collect();
    let local = identity_of(world.get("local").unwrap());
    let channel = text(world, "channel");
    let mut store = MemoryStore::new(&channel, &local.id, members);
    store.voided = list(field("voided")).iter().map(number).collect();
    for row in list(field("local")) {
        store.log.lock().unwrap().rows.push(StoredEvent {
            seq: number(row.get("seq").unwrap()),
            envelope: row.get("envelope").unwrap().clone(),
        });
    }
    let store = Arc::new(store);
    let engine = SyncEngine::new(Arc::clone(&store));
    let peer = SyncPeer {
        identity: identity_of(world.get("peer").unwrap()),
        positions: field("positions") == &JsValue::Bool(true),
    };
    let mut connection = 1;
    let mut steps = Vec::new();
    for step in list(field("steps")) {
        let sent = match step.as_str_units().and_then(|found| found.to_utf8()) {
            Some(name) if name == "reconnect" => {
                engine.disconnected(connection);
                connection += 1;
                Ok(Vec::new())
            }
            Some(name) if name == "announce" => engine.announce(connection, &peer).await,
            Some(name) if name == "exchange" => engine.exchange(connection, &peer).await,
            Some(name) if name == "reset" => {
                engine.reset_cursors();
                Ok(Vec::new())
            }
            Some(_) => engine.tick(connection, &peer).await,
            None => engine
                .handle(connection, &peer, frame(step.clone()))
                .await
                .map(|outcome| outcome.replies),
        }
        .map(|sent| {
            sent.into_iter()
                .map(|reply| reply.frame)
                .collect::<Vec<_>>()
        });
        steps.push(match sent {
            Ok(frames) => Value::Array(frames.iter().map(plain).collect()),
            Err(_) => Value::String("error".into()),
        });
    }
    serde_json::json!({ "steps": steps, "stored": store.log.lock().unwrap().stored })
}

#[tokio::test]
async fn every_sequence_ends_as_in_the_transport_of_1_0_2() {
    let (mut compared, mut differing) = (0, 0);
    let mut corrected = std::collections::BTreeSet::new();
    for seed in [1, 977, 31_337] {
        let world = reference(seed);
        for case in list(world.get("cases").unwrap()) {
            let mut expected = plain(case.get("expected").unwrap());
            expected.as_object_mut().unwrap().remove("cursor");
            let used = expected.as_object_mut().unwrap().remove("used").unwrap();
            let actual = replay(&world, case).await;
            assert_eq!(
                actual,
                expected,
                "seed {seed}, {}: {}",
                text(case, "name"),
                stringify(case.get("steps").unwrap())
            );
            compared += 1;
            if case.get("differs") == Some(&JsValue::Bool(true)) {
                differing += 1;
                let steps = stringify(case.get("steps").unwrap());
                let used = used.as_array().unwrap();
                assert!(
                    steps.contains("\"exchange\"")
                        || steps.contains("\"reset\"")
                        || !used.is_empty(),
                    "{steps}"
                );
                corrected.extend(used.iter().map(ToString::to_string));
            }
        }
    }
    assert!(compared > 1200);
    eprintln!("{differing} of {compared} sequences use the accepted difference");
    assert!(differing > 0);
    assert_eq!(corrected.len(), 2, "{corrected:?}");
}

fn hub(seed: u8, name: &str) -> Identity {
    let seed = base64_of([seed; 32]);
    identity(Some(Secret::new(seed)), name).unwrap()
}

fn base64_of(bytes: [u8; 32]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

const CHANNEL: &str = "018f47f2-a662-7ba4-a43f-f4ac61844f4f";

fn message(author: &Identity, number: u32) -> JsValue {
    let string = |value: &str| JsValue::String(value.into());
    let mut fields: Vec<(&str, JsValue)> = vec![
        ("version", JsValue::Number(1.0)),
        ("channel_id", string(CHANNEL)),
        ("origin_hub_id", string(&author.public().id)),
        ("origin_peer_public_key", string(&author.public().signing)),
        ("origin_agent_id", JsValue::Null),
        ("kind", string("message")),
        ("occurred_at", string("2026-12-29T20:00:00.000Z")),
        ("payload", JsValue::Object(Vec::new())),
    ];
    let id = format!("018f47f2-a661-7b7d-a847-{number:012}");
    fields.push(("id", string(&id)));
    let entries = |fields: Vec<(&str, JsValue)>| {
        fields
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect()
    };
    let proof = sign(&JsValue::Object(entries(fields.clone())), author).unwrap();
    fields.push(("signature", string(&proof)));
    JsValue::Object(entries(fields))
}

struct Side {
    store: Arc<MemoryStore>,
    engine: SyncEngine<MemoryStore>,
    /// The other hub, as this one sees it.
    peer: SyncPeer,
}

fn side(own: &Identity, other: &Identity, messages: &[JsValue]) -> Side {
    let members = [own, other]
        .map(|hub| MemberRecord {
            identity: hub.public().clone(),
            removed: false,
        })
        .to_vec();
    let store = Arc::new(MemoryStore::new(CHANNEL, &own.public().id, members));
    for message in messages {
        store.append(message.clone());
    }
    Side {
        engine: SyncEngine::new(Arc::clone(&store)),
        store,
        peer: SyncPeer {
            identity: other.public().clone(),
            positions: true,
        },
    }
}

/// Connects both hubs and delivers every frame until neither has more to say. Returns the number
/// of events sent.
async fn converge(left: &Side, right: &Side, connection: u64) -> usize {
    let mut queue = std::collections::VecDeque::new();
    for (from_left, side) in [(true, left), (false, right)] {
        for sent in side.engine.announce(connection, &side.peer).await.unwrap() {
            queue.push_back((from_left, sent.frame));
        }
    }
    let mut events = 0;
    let mut delivered = 0;
    while let Some((from_left, sent)) = queue.pop_front() {
        delivered += 1;
        assert!(delivered < 1000, "the hubs never stop talking");
        events += list(sent.get("events").unwrap_or(&JsValue::Null)).len();
        let target = if from_left { right } else { left };
        let outcome = target
            .engine
            .handle(connection, &target.peer, frame(sent))
            .await
            .unwrap();
        let mut replies = outcome.replies;
        if !outcome.committed.is_empty() {
            replies.extend(
                target
                    .engine
                    .announce(connection, &target.peer)
                    .await
                    .unwrap(),
            );
        }
        queue.extend(replies.into_iter().map(|reply| (!from_left, reply.frame)));
    }
    left.engine.disconnected(connection);
    right.engine.disconnected(connection);
    events
}

#[tokio::test]
async fn holes_disorder_repeats_and_a_restored_backup_converge() {
    let (a, b) = (hub(1, "A"), hub(2, "B"));
    let all: Vec<JsValue> = (0..120)
        .map(|n| message(if n % 2 == 0 { &a } else { &b }, n))
        .collect();
    // A hole in the middle of one log, the other in another order and with a repeated event.
    let with_hole: Vec<JsValue> = all[..30].iter().chain(&all[70..]).cloned().collect();
    let mut shuffled: Vec<JsValue> = all.iter().rev().cloned().collect();
    shuffled.push(all[3].clone());
    let (left, right) = (side(&a, &b, &with_hole), side(&b, &a, &shuffled));
    converge(&left, &right, 1).await;
    let expected = side(&a, &b, &all).store.ids();
    assert_eq!(left.store.ids(), expected);
    let mut theirs = right.store.ids();
    theirs.dedup();
    assert_eq!(theirs, expected);

    // A first connection reads both logs; the cursors outlive it, so the next carries nothing.
    let (left, right) = (side(&a, &b, &all), side(&b, &a, &all));
    assert_eq!(converge(&left, &right, 1).await, 2 * all.len());
    assert_eq!(converge(&left, &right, 2).await, 0);

    // A hub restored from an old backup, with the cursors of the other already past its head.
    let restored = side(&a, &b, &all[..10]);
    converge(&restored, &right, 3).await;
    assert_eq!(restored.store.ids(), expected);
    assert_eq!(right.store.ids(), expected);
}

#[tokio::test]
async fn a_failure_of_the_store_keeps_the_cursor_before_the_event() {
    let (a, b) = (hub(1, "A"), hub(2, "B"));
    let left = side(&a, &b, &[]);
    let have = |last: u64| {
        frame(
            hub_js::parse(&format!(
                r#"{{"type":"ih_have","channel_id":"{CHANNEL}","last":{last}}}"#
            ))
            .unwrap(),
        )
    };
    let page = || {
        let envelope = stringify(&message(&b, 1));
        frame(
            hub_js::parse(&format!(
                r#"{{"type":"ih_page","channel_id":"{CHANNEL}","cursor":1,"last":1,"events":[{{"seq":1,"envelope":{envelope}}}]}}"#
            ))
            .unwrap(),
        )
    };
    let engine = &left.engine;
    engine.handle(1, &left.peer, have(1)).await.unwrap();
    left.store.failing.store(true, Ordering::Release);
    let failed = engine.handle(1, &left.peer, page()).await.unwrap();
    assert!(failed.interrupted.is_some() && failed.replies.is_empty());
    left.store.failing.store(false, Ordering::Release);
    let asked = engine.tick(1, &left.peer).await.unwrap();
    let mut asked = asked.iter().map(|reply| &reply.frame);
    let pull = asked.find(|sent| text(sent, "type") == "ih_pull");
    assert_eq!(number(pull.unwrap().get("after").unwrap()), 0);
    let done = engine.handle(1, &left.peer, page()).await.unwrap();
    assert_eq!(done.committed.len(), 1);
}

#[tokio::test]
async fn frames_with_channel_data_stop_at_their_gate_once_the_member_is_removed() {
    let (a, b) = (hub(1, "A"), hub(2, "B"));
    let side = side(&a, &b, &[message(&a, 0)]);
    let pull = || {
        frame(
            hub_js::parse(&format!(
                r#"{{"type":"ih_pull","channel_id":"{CHANNEL}","after":0}}"#
            ))
            .unwrap(),
        )
    };
    let mut sent = side.engine.announce(1, &side.peer).await.unwrap();
    let served = side.engine.handle(1, &side.peer, pull()).await.unwrap();
    sent.extend(served.replies);
    assert_eq!(sent.len(), 2);
    let gates: Vec<_> = sent.into_iter().map(|reply| reply.gate.unwrap()).collect();
    for gate in &gates {
        assert!(gate().await.unwrap());
    }
    side.store.revoked.store(true, Ordering::Release);
    for gate in &gates {
        assert!(!gate().await.unwrap());
    }
    // The refusal carries no channel data and still has to reach the hub that asked.
    let refused = side.engine.handle(1, &side.peer, pull()).await.unwrap();
    assert!(refused.replies.iter().all(|reply| reply.gate.is_none()));
    assert_eq!(refused.replies.len(), 1);
}
