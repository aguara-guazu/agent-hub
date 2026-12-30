use std::error::Error;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsValue, stringify};
use hub_net::{
    CommitEvent, CommitResult, DecodedFrame, Identity, NetError, NetFuture, StoredEvent,
    SyncEngine, SyncStore, identity, sign,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const NOW: &str = "2026-12-29T20:00:00.000Z";

fn object(entries: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn string(value: &str) -> JsValue {
    JsValue::String(value.into())
}

fn test_identity() -> TestResult<Identity> {
    Ok(identity(
        Some(Secret::new("CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk")),
        "Origin",
    )?)
}

fn signed_envelope(identity: &Identity) -> TestResult<JsValue> {
    let unsigned = object(vec![
        ("version", JsValue::Number(1.0)),
        ("id", string("018f47f2-a661-7b7d-a847-327e7928e912")),
        ("channel_id", string("018f47f2-a662-7ba4-a43f-f4ac61844f4f")),
        ("origin_seq", JsValue::Number(1.0)),
        ("origin_hub_id", string(&identity.public().id)),
        ("origin_peer_public_key", string(&identity.public().signing)),
        ("origin_agent_id", JsValue::Null),
        ("kind", string("message")),
        ("occurred_at", string(NOW)),
        ("payload", object(vec![("type", string("message"))])),
    ]);
    let proof = sign(&unsigned, identity)?;
    let JsValue::Object(mut fields) = unsigned else {
        return Err(std::io::Error::other("unsigned envelope is not an object").into());
    };
    fields.push(("signature".into(), string(&proof)));
    Ok(JsValue::Object(fields))
}

#[derive(Clone, Default)]
struct State {
    events: Vec<String>,
    cursor: u64,
}

struct MemoryStore {
    local_id: String,
    origin: InterhubPeerIdentity,
    state: Mutex<State>,
    fail_at: AtomicU8,
}

impl MemoryStore {
    fn set_failure(&self, step: u8) {
        self.fail_at.store(step, Ordering::Release);
    }

    fn snapshot(&self) -> Result<State, NetError> {
        self.state
            .lock()
            .map(|state| state.clone())
            .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))
    }
}

impl SyncStore for MemoryStore {
    fn local_hub_id(&self) -> NetFuture<'_, String> {
        Box::pin(async { Ok(self.local_id.clone()) })
    }

    fn is_member<'a>(&'a self, _channel_id: &'a str, _hub_id: &'a str) -> NetFuture<'a, bool> {
        Box::pin(async { Ok(true) })
    }

    fn cursor<'a>(&'a self, _peer_id: &'a str, _channel_id: &'a str) -> NetFuture<'a, u64> {
        Box::pin(async { Ok(self.snapshot()?.cursor) })
    }

    fn last_sequence<'a>(&'a self, _channel_id: &'a str) -> NetFuture<'a, u64> {
        Box::pin(async { Ok(self.snapshot()?.cursor) })
    }

    fn page<'a>(
        &'a self,
        _channel_id: &'a str,
        _after: u64,
        _limit: usize,
        _max_bytes: usize,
    ) -> NetFuture<'a, Vec<StoredEvent>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn origin_identity<'a>(
        &'a self,
        _channel_id: &'a str,
        origin_hub_id: &'a str,
    ) -> NetFuture<'a, Option<InterhubPeerIdentity>> {
        Box::pin(async move { Ok((origin_hub_id == self.origin.id).then(|| self.origin.clone())) })
    }

    fn commit_event_and_cursor(&self, command: CommitEvent) -> NetFuture<'_, CommitResult> {
        Box::pin(async move {
            let mut staged = self.snapshot()?;
            if !staged.events.contains(&command.envelope.id) {
                staged.events.push(command.envelope.id.clone());
            }
            if self.fail_at.load(Ordering::Acquire) == 1 {
                return Err(NetError::new(500, "injected", "failed after event"));
            }
            staged.cursor = command.remote_seq;
            if self.fail_at.load(Ordering::Acquire) == 2 {
                return Err(NetError::new(500, "injected", "failed after cursor"));
            }
            *self
                .state
                .lock()
                .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))? = staged;
            Ok(CommitResult {
                stored: true,
                local_seq: Some(command.remote_seq),
            })
        })
    }

    fn commit_cursor<'a>(
        &'a self,
        _peer_id: &'a str,
        _channel_id: &'a str,
        cursor: u64,
    ) -> NetFuture<'a, ()> {
        Box::pin(async move {
            self.state
                .lock()
                .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))?
                .cursor = cursor;
            Ok(())
        })
    }
}

fn have_frame(last: u64) -> DecodedFrame {
    let value = object(vec![
        ("type", string("ih_have")),
        ("channel_id", string("018f47f2-a662-7ba4-a43f-f4ac61844f4f")),
        ("last", JsValue::Number(last as f64)),
    ]);
    DecodedFrame {
        bytes: stringify(&value).len(),
        value,
    }
}

fn page_frame(envelope: JsValue, cursor: u64, last: u64) -> DecodedFrame {
    let value = object(vec![
        ("type", string("ih_page")),
        ("channel_id", string("018f47f2-a662-7ba4-a43f-f4ac61844f4f")),
        ("cursor", JsValue::Number(cursor as f64)),
        ("last", JsValue::Number(last as f64)),
        (
            "events",
            JsValue::Array(vec![object(vec![
                ("seq", JsValue::Number(1.0)),
                ("envelope", envelope),
            ])]),
        ),
    ]);
    DecodedFrame {
        bytes: stringify(&value).len(),
        value,
    }
}

#[tokio::test]
async fn event_and_cursor_commit_is_atomic_at_each_failure_point() -> TestResult {
    let origin = test_identity()?;
    let envelope = signed_envelope(&origin)?;
    let store = Arc::new(MemoryStore {
        local_id: "f".repeat(64),
        origin: origin.public().clone(),
        state: Mutex::new(State::default()),
        fail_at: AtomicU8::new(0),
    });
    let engine = SyncEngine::new(Arc::clone(&store));
    let peer = origin.public().clone();

    for failure in [1, 2] {
        store.set_failure(failure);
        let request = engine.handle(&peer, have_frame(1)).await?;
        assert_eq!(request.replies.len(), 1);
        assert!(
            engine
                .handle(&peer, page_frame(envelope.clone(), 1, 1))
                .await
                .is_err()
        );
        let state = store.snapshot()?;
        assert!(state.events.is_empty());
        assert_eq!(state.cursor, 0);
    }

    store.set_failure(0);
    let request = engine.handle(&peer, have_frame(1)).await?;
    assert_eq!(request.replies.len(), 1);
    let outcome = engine.handle(&peer, page_frame(envelope, 1, 1)).await?;
    assert_eq!(outcome.committed.len(), 1);
    let state = store.snapshot()?;
    assert_eq!(state.events, vec!["018f47f2-a661-7b7d-a847-327e7928e912"]);
    assert_eq!(state.cursor, 1);
    Ok(())
}

fn sequence_field(value: &JsValue, key: &str) -> Option<u64> {
    match value.get(key) {
        Some(JsValue::Number(number)) if *number >= 0.0 => Some(*number as u64),
        _ => None,
    }
}

#[tokio::test]
async fn pages_require_a_pull_continue_until_last_and_reset_lower_heads() -> TestResult {
    let origin = test_identity()?;
    let envelope = signed_envelope(&origin)?;
    let store = Arc::new(MemoryStore {
        local_id: "f".repeat(64),
        origin: origin.public().clone(),
        state: Mutex::new(State::default()),
        fail_at: AtomicU8::new(0),
    });
    let engine = SyncEngine::new(Arc::clone(&store));
    let peer = origin.public().clone();

    let first_pull = engine.handle(&peer, have_frame(2)).await?;
    assert_eq!(sequence_field(&first_pull.replies[0], "after"), Some(0));
    let first_page = engine
        .handle(&peer, page_frame(envelope.clone(), 1, 2))
        .await?;
    assert_eq!(sequence_field(&first_page.replies[0], "after"), Some(1));

    let fresh_engine = SyncEngine::new(Arc::clone(&store));
    assert!(
        fresh_engine
            .handle(&peer, page_frame(envelope, 2, 2))
            .await
            .is_err()
    );
    assert_eq!(store.snapshot()?.cursor, 1);

    *store
        .state
        .lock()
        .map_err(|_| std::io::Error::other("lock poisoned"))? = State {
        events: Vec::new(),
        cursor: 5,
    };
    let reset = fresh_engine.handle(&peer, have_frame(2)).await?;
    assert_eq!(sequence_field(&reset.replies[0], "after"), Some(0));
    assert_eq!(store.snapshot()?.cursor, 0);
    Ok(())
}
