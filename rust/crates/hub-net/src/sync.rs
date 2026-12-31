//! Replication of channel logs between hubs, as `InterhubTransport` of 1.0.x does it. Cursors are
//! kept in memory: after a restart each log is read again and known events are discarded.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::schema::{self, Schema};
use hub_js::{JsString, JsValue, KeyOrder, canonical, stringify};

use crate::limits::{HAVE_LIMIT, PAGE_LIMIT, PULL_LIMIT};
use crate::positions::{PositionRow, missing, positions, positions_schema, positions_value};
use crate::{
    DecodedFrame, MemberPort, NetError, NetFuture, PeerSender, SendGate, VerifiedEnvelope,
    authenticate_envelope, inspect_envelope, member_gate,
};

const PAGE_EVENTS: usize = 50;
const PAGE_BYTES: usize = 1_000_000;
const REMOTE_CHANNELS_PER_PEER: usize = 512;

/// Chosen by the caller, one per transport connection.
pub type ConnectionId = u64;

#[derive(Clone, Debug, PartialEq)]
pub struct SyncPeer {
    pub identity: InterhubPeerIdentity,
    /// The peer announced `POSITIONS_V1`.
    pub positions: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredEvent {
    pub seq: u64,
    pub envelope: JsValue,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CommitEvent {
    /// The peer that delivered the event.
    pub via: String,
    pub envelope: VerifiedEnvelope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitResult {
    pub stored: bool,
    pub local_seq: Option<u64>,
}

/// A frame of the engine with the gate it has to leave through.
pub struct SyncReply {
    pub frame: JsValue,
    /// Present on the frames that carry channel data.
    pub gate: Option<SendGate>,
}

impl SyncReply {
    fn open(frame: JsValue) -> Self {
        Self { frame, gate: None }
    }

    pub async fn send(&self, session: &PeerSender) -> Result<(), NetError> {
        match &self.gate {
            Some(gate) => session.send_gated(&self.frame, Arc::clone(gate)).await,
            None => session.send(&self.frame).await,
        }
    }
}

impl std::fmt::Debug for SyncReply {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SyncReply")
            .field("frame", &self.frame)
            .field("gated", &self.gate.is_some())
            .finish()
    }
}

#[derive(Debug, Default)]
pub struct SyncOutcome {
    pub replies: Vec<SyncReply>,
    pub committed: Vec<CommitResult>,
    /// Events dropped for good, with the reason.
    pub rejected: Vec<NetError>,
    /// A failure of this hub that left the cursor before the event.
    pub interrupted: Option<NetError>,
}

/// The log of this hub. A failure of the store itself has a status of 500 or more; a lower one
/// rejects the event for good.
pub trait SyncStore: MemberPort {
    fn last_sequence<'a>(&'a self, channel_id: &'a str) -> NetFuture<'a, u64>;
    fn page<'a>(
        &'a self,
        channel_id: &'a str,
        after: u64,
        limit: usize,
    ) -> NetFuture<'a, Vec<StoredEvent>>;
    /// Whether a sequence was reserved and never written.
    fn is_voided(&self, seq: u64) -> NetFuture<'_, bool>;
    fn position_rows<'a>(&'a self, channel_id: &'a str) -> NetFuture<'a, Vec<PositionRow>>;
    fn has_event<'a>(&'a self, id: &'a str) -> NetFuture<'a, bool>;
    /// Checks the authority of the origin for this kind, stores the event and applies it before
    /// returning, so that the next event of the page is checked against its effects.
    ///
    /// Once the event is stored, a failure to apply it is not an error of this call: the event is
    /// read again as known and would never be applied, so the failure is recorded to be retried.
    /// Events of this hub that come back are stored without being applied.
    fn commit_event(&self, command: CommitEvent) -> NetFuture<'_, CommitResult>;
}

#[derive(Clone, Copy, Default)]
struct Request {
    applying: bool,
    /// Asked before `reset_cursors`: its page is applied and moves no cursor.
    stale: bool,
}

#[derive(Default)]
struct Connection {
    requests: HashMap<String, Request>,
    announced: HashMap<String, u64>,
    /// Head of each channel as the peer announced it, in order of arrival.
    remote: Vec<(String, u64)>,
    /// Channels whose positions were already looked at since the connection or the last
    /// `exchange`. A page tells the head of a channel, and only `ih_have` puts it here.
    compared: HashSet<String>,
}

impl Connection {
    fn remote(&self, channel_id: &str) -> Option<u64> {
        let found = self.remote.iter().find(|(id, _)| id == channel_id);
        found.map(|(_, last)| *last)
    }

    fn set_remote(&mut self, channel_id: &str, last: u64) {
        match self.remote.iter_mut().find(|(id, _)| id == channel_id) {
            Some(entry) => entry.1 = last,
            None => self.remote.push((channel_id.to_owned(), last)),
        }
    }
}

#[derive(Default)]
struct State {
    connections: HashMap<ConnectionId, Connection>,
    /// By peer and channel, so that they outlive the connection.
    cursors: HashMap<(String, String), u64>,
    /// Number of calls to `reset_cursors`.
    resets: u64,
    /// By peer and channel, how far its requests were answered.
    served: HashMap<(String, String), u64>,
}

impl State {
    /// 1.0.x may ask twice for the same events, and what a page brings after one that it already
    /// has is lost there: a repeated request is answered with no more than the first time.
    fn serve(
        &mut self,
        key: (String, String),
        after: u64,
        cursor: u64,
        events: &mut Vec<StoredEvent>,
    ) -> u64 {
        let served = self.served.entry(key).or_default();
        if after >= *served {
            *served = cursor;
            return cursor;
        }
        events.retain(|event| event.seq <= *served);
        cursor.min(*served)
    }
}

pub struct SyncEngine<S: SyncStore> {
    store: Arc<S>,
    state: Mutex<State>,
}

impl<S: SyncStore> SyncEngine<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self {
            store,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Every critical section leaves the maps consistent.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn disconnected(&self, connection: ConnectionId) {
        self.state().connections.remove(&connection);
    }

    /// To be called after a restore: a restored log may have holes under a high head, so every
    /// peer is read again from the beginning.
    pub fn reset_cursors(&self) {
        let mut state = self.state();
        state.cursors.clear();
        state.resets += 1;
        for connection in state.connections.values_mut() {
            for request in connection.requests.values_mut() {
                request.stale = true;
            }
        }
    }

    /// Forgets what was announced on this connection and what the peer announced, and announces
    /// again. Requests in course go on with the following pages, and the next `ih_have` compares
    /// positions again. In 1.0.x a page that arrives in between prevents that comparison.
    pub async fn exchange(
        &self,
        connection: ConnectionId,
        peer: &SyncPeer,
    ) -> Result<Vec<SyncReply>, NetError> {
        if let Some(found) = self.state().connections.get_mut(&connection) {
            found.announced.clear();
            found.remote.clear();
            found.compared.clear();
        }
        self.announce(connection, peer).await
    }

    /// A reply or announcement that could not be written: it is sent again later.
    pub fn unsent(&self, connection: ConnectionId, frame: &JsValue) {
        let text = |key: &str| frame.get(key).and_then(JsValue::as_str_units)?.to_utf8();
        let (Some(kind), Some(channel_id)) = (text("type"), text("channel_id")) else {
            return;
        };
        let mut state = self.state();
        let Some(found) = state.connections.get_mut(&connection) else {
            return;
        };
        match kind.as_str() {
            "ih_pull" => {
                found.requests.remove(&channel_id);
            }
            "ih_have" => {
                found.announced.remove(&channel_id);
            }
            _ => {}
        }
    }

    fn gated(&self, frame: JsValue, channel_id: &str, peer: &SyncPeer) -> SyncReply {
        SyncReply {
            frame,
            gate: Some(member_gate(
                Arc::clone(&self.store),
                channel_id,
                &peer.identity.id,
            )),
        }
    }

    async fn shares(&self, channel_id: &str, peer: &SyncPeer) -> Result<bool, NetError> {
        let local = self.store.local_hub_id().await?;
        Ok(self.store.is_member(channel_id, &local).await?
            && self.store.is_member(channel_id, &peer.identity.id).await?)
    }

    /// `ih_have` for the shared channels whose head changed since it was last told.
    pub async fn announce(
        &self,
        connection: ConnectionId,
        peer: &SyncPeer,
    ) -> Result<Vec<SyncReply>, NetError> {
        if peer.identity.id == self.store.local_hub_id().await? {
            return Ok(Vec::new());
        }
        let mut frames = Vec::new();
        for channel_id in self.store.member_channels().await? {
            if !self.store.is_member(&channel_id, &peer.identity.id).await? {
                continue;
            }
            let last = self.store.last_sequence(&channel_id).await?;
            let told = self
                .state()
                .connections
                .entry(connection)
                .or_default()
                .announced
                .insert(channel_id.clone(), last);
            if told == Some(last) {
                continue;
            }
            let mut frame = vec![
                ("type".into(), string("ih_have")),
                ("channel_id".into(), string(&channel_id)),
                ("last".into(), JsValue::Number(last as f64)),
            ];
            if peer.positions {
                let local = positions(self.store.position_rows(&channel_id).await?);
                frame.push(("positions".into(), positions_value(&local)));
            }
            frames.push(self.gated(JsValue::Object(frame), &channel_id, peer));
        }
        Ok(frames)
    }

    /// The periodic pass over one connection: announcements and the requests still owed.
    pub async fn tick(
        &self,
        connection: ConnectionId,
        peer: &SyncPeer,
    ) -> Result<Vec<SyncReply>, NetError> {
        let mut frames = self.announce(connection, peer).await?;
        let channels: Vec<String> = self
            .state()
            .connections
            .get(&connection)
            .map(|found| found.remote.iter().map(|(id, _)| id.clone()).collect())
            .unwrap_or_default();
        for channel_id in channels {
            frames.extend(self.pull(connection, peer, &channel_id).await?);
        }
        Ok(frames)
    }

    /// The next request of a channel, unless one is already in course.
    async fn pull(
        &self,
        connection: ConnectionId,
        peer: &SyncPeer,
        channel_id: &str,
    ) -> Result<Option<SyncReply>, NetError> {
        let idle = |state: &State| {
            state.connections.get(&connection).and_then(|found| {
                let last = found.remote(channel_id)?;
                (!found.requests.contains_key(channel_id)).then_some(last)
            })
        };
        if idle(&self.state()).is_none() || !self.shares(channel_id, peer).await? {
            return Ok(None);
        }
        let mut state = self.state();
        let Some(last) = idle(&state) else {
            return Ok(None);
        };
        let key = (peer.identity.id.clone(), channel_id.to_owned());
        let cursor = state.cursors.entry(key).or_default();
        // A peer whose log restarted announces a lower head: it is read from the beginning.
        if last < *cursor {
            *cursor = 0;
        }
        let after = *cursor;
        if last <= after {
            return Ok(None);
        }
        if let Some(found) = state.connections.get_mut(&connection) {
            found
                .requests
                .insert(channel_id.to_owned(), Request::default());
        }
        Ok(Some(SyncReply::open(pull_value(channel_id, after))))
    }

    /// An error means a frame that breaks the protocol: the connection is to be closed.
    pub async fn handle(
        &self,
        connection: ConnectionId,
        peer: &SyncPeer,
        frame: DecodedFrame,
    ) -> Result<SyncOutcome, NetError> {
        match parse_frame(frame)? {
            SyncFrame::Have {
                channel_id,
                last,
                positions: told,
            } => self.on_have(connection, peer, channel_id, last, told).await,
            SyncFrame::Pull { channel_id, after } => self.on_pull(peer, channel_id, after).await,
            SyncFrame::Page {
                channel_id,
                cursor,
                last,
                events,
            } => {
                let page = Page {
                    cursor,
                    last,
                    events,
                };
                self.on_page(connection, peer, channel_id, page).await
            }
        }
    }

    async fn on_have(
        &self,
        connection: ConnectionId,
        peer: &SyncPeer,
        channel_id: String,
        last: u64,
        told: Option<Vec<(String, String)>>,
    ) -> Result<SyncOutcome, NetError> {
        let first = {
            let mut state = self.state();
            let found = state.connections.entry(connection).or_default();
            if found.remote(&channel_id).is_none() && found.remote.len() >= REMOTE_CHANNELS_PER_PEER
            {
                return Ok(SyncOutcome::default());
            }
            !found.compared.contains(&channel_id)
        };
        if peer.positions
            && first
            && let Some(told) = told
            && self.shares(&channel_id, peer).await?
        {
            let local = positions(self.store.position_rows(&channel_id).await?);
            let told = told
                .iter()
                .map(|(signer, hash)| (signer.as_str(), hash.as_str()));
            if missing(&local, told) {
                let key = (peer.identity.id.clone(), channel_id.clone());
                self.state().cursors.remove(&key);
            }
        }
        {
            let mut state = self.state();
            let found = state.connections.entry(connection).or_default();
            found.set_remote(&channel_id, last);
            found.compared.insert(channel_id.clone());
        }
        Ok(SyncOutcome {
            replies: self
                .pull(connection, peer, &channel_id)
                .await?
                .into_iter()
                .collect(),
            ..SyncOutcome::default()
        })
    }

    async fn on_pull(
        &self,
        peer: &SyncPeer,
        channel_id: String,
        after: u64,
    ) -> Result<SyncOutcome, NetError> {
        let reply = if !self.shares(&channel_id, peer).await? {
            SyncReply::open(page_value(None, &channel_id, after, after, Vec::new()))
        } else {
            let mut events = Vec::new();
            let (mut cursor, mut bytes) = (after, 0);
            for row in self.store.page(&channel_id, after, PAGE_EVENTS).await? {
                let size = stringify(&row.envelope).len();
                if !events.is_empty() && bytes + size > PAGE_BYTES {
                    break;
                }
                cursor = row.seq;
                bytes += size;
                events.push(row);
            }
            let key = (peer.identity.id.clone(), channel_id.clone());
            let cursor = self.state().serve(key, after, cursor, &mut events);
            let voided = after.saturating_add(1);
            let voided = (peer.positions && self.store.is_voided(voided).await?).then_some(voided);
            let last = self.store.last_sequence(&channel_id).await?;
            let page = page_value(voided, &channel_id, cursor, last, events);
            self.gated(page, &channel_id, peer)
        };
        Ok(SyncOutcome {
            replies: vec![reply],
            ..SyncOutcome::default()
        })
    }

    async fn on_page(
        &self,
        connection: ConnectionId,
        peer: &SyncPeer,
        channel_id: String,
        page: Page,
    ) -> Result<SyncOutcome, NetError> {
        let key = (peer.identity.id.clone(), channel_id.clone());
        let (before, resets) = {
            let mut state = self.state();
            let resets = state.resets;
            let Some(request) = state
                .connections
                .get_mut(&connection)
                .and_then(|found| found.requests.get_mut(&channel_id))
                .filter(|request| !request.applying)
            else {
                return Ok(SyncOutcome::default());
            };
            // The request stays in course while its page is applied.
            request.applying = true;
            let before = state.cursors.get(&key).copied().unwrap_or_default();
            (before, resets)
        };
        let mut outcome = SyncOutcome::default();
        let finished = |state: &mut State| {
            let request = state
                .connections
                .get_mut(&connection)
                .and_then(|found| found.requests.remove(&channel_id));
            state.resets != resets || request.is_some_and(|request| request.stale)
        };
        if page.cursor < before {
            let stale = finished(&mut self.state());
            if stale {
                outcome
                    .replies
                    .extend(self.pull(connection, peer, &channel_id).await?);
            }
            return Ok(outcome);
        }
        let mut cursor = before;
        for event in page.events {
            // Two connections of the same peer read with one cursor, so a page may begin before it.
            if event.seq <= cursor {
                continue;
            }
            if event.seq > page.cursor {
                break;
            }
            match self.receive(&event.envelope, peer).await {
                Ok(Some(result)) => outcome.committed.push(result),
                Ok(None) => {}
                Err(error) if error.status < 500 => outcome.rejected.push(error),
                Err(error) => {
                    outcome.interrupted = Some(error);
                    break;
                }
            }
            cursor = event.seq;
        }
        if outcome.interrupted.is_none() {
            cursor = page.cursor;
        }
        {
            let mut state = self.state();
            if !finished(&mut state) {
                state.cursors.insert(key, cursor);
            }
            if let Some(found) = state.connections.get_mut(&connection) {
                let last = found.remote(&channel_id).unwrap_or_default().max(page.last);
                found.set_remote(&channel_id, last);
            }
        }
        if outcome.interrupted.is_none() {
            outcome
                .replies
                .extend(self.pull(connection, peer, &channel_id).await?);
        }
        Ok(outcome)
    }

    /// Verifies one replicated event against this hub's membership and stores it. `None` when it
    /// was already stored.
    async fn receive(
        &self,
        envelope: &JsValue,
        via: &SyncPeer,
    ) -> Result<Option<CommitResult>, NetError> {
        let known = envelope
            .get("id")
            .and_then(JsValue::as_str_units)
            .and_then(JsString::to_utf8);
        if let Some(id) = known
            && self.store.has_event(&id).await?
        {
            return Ok(None);
        }
        let bytes = canonical(envelope, KeyOrder::CodeUnits).len();
        let inspected = inspect_envelope(envelope, bytes)?;
        let forbidden = |message: &str| NetError::new(403, "event_forbidden", message);
        let channel_id = inspected.channel_id.clone();
        let local = self.store.local_hub_id().await?;
        if !self.store.is_member(&channel_id, &local).await? {
            return Err(forbidden("Este hub no participa del canal"));
        }
        if !self.store.is_member(&channel_id, &via.identity.id).await? {
            return Err(forbidden("El peer no pertenece al canal"));
        }
        let origin = self
            .store
            .member(&channel_id, &inspected.origin_hub_id)
            .await?
            .ok_or_else(|| forbidden("El origen del evento no pertenece al canal"))?;
        if origin.removed {
            return Err(forbidden("El origen ya no pertenece al canal"));
        }
        let envelope = authenticate_envelope(inspected, &origin.identity)?;
        let result = self
            .store
            .commit_event(CommitEvent {
                via: via.identity.id.clone(),
                envelope,
            })
            .await?;
        Ok(result.stored.then_some(result))
    }
}

struct Page {
    cursor: u64,
    last: u64,
    events: Vec<PageEvent>,
}

#[derive(Clone, Debug, PartialEq)]
struct PageEvent {
    seq: u64,
    envelope: JsValue,
}

#[derive(Clone, Debug, PartialEq)]
enum SyncFrame {
    Have {
        channel_id: String,
        last: u64,
        /// Signer and hash of each position.
        positions: Option<Vec<(String, String)>>,
    },
    Pull {
        channel_id: String,
        after: u64,
    },
    Page {
        channel_id: String,
        cursor: u64,
        last: u64,
        events: Vec<PageEvent>,
    },
}

fn sequence() -> Schema {
    schema::number().int().min(0)
}

fn have_schema() -> Schema {
    schema::object(vec![
        ("type", schema::one_of(&["ih_have"])),
        ("positions", positions_schema().optional()),
        ("channel_id", schema::string().uuid()),
        ("last", sequence()),
    ])
    .strict()
}

fn pull_schema() -> Schema {
    schema::object(vec![
        ("type", schema::one_of(&["ih_pull"])),
        ("channel_id", schema::string().uuid()),
        ("after", sequence()),
    ])
    .strict()
}

fn page_schema() -> Schema {
    schema::object(vec![
        ("type", schema::one_of(&["ih_page"])),
        ("voided", sequence().optional()),
        ("channel_id", schema::string().uuid()),
        ("cursor", sequence()),
        ("last", sequence()),
        (
            "events",
            schema::array(
                schema::object(vec![("seq", sequence()), ("envelope", schema::any())]).strict(),
            )
            .max(PAGE_EVENTS as u32),
        ),
    ])
    .strict()
}

fn utf8(value: &JsValue) -> Result<String, NetError> {
    value
        .as_str_units()
        .and_then(JsString::to_utf8)
        .ok_or_else(|| NetError::invalid("sync_frame_invalid", "se esperaba texto UTF-8"))
}

fn field<'a>(value: &'a JsValue, key: &str) -> Result<&'a JsValue, NetError> {
    value
        .get(key)
        .ok_or_else(|| NetError::invalid("sync_frame_invalid", format!("falta {key}")))
}

fn number(value: &JsValue) -> Result<u64, NetError> {
    match value {
        JsValue::Number(number) if *number >= 0.0 => Ok(*number as u64),
        _ => Err(NetError::invalid(
            "sync_frame_invalid",
            "se esperaba una secuencia",
        )),
    }
}

fn validate_shape(schema: &Schema, value: &JsValue) -> Result<(), NetError> {
    schema
        .parse(Some(&value.to_serde()))
        .map(|_| ())
        .map_err(|failure| {
            let error = hub_contracts::ContractError::from(failure);
            NetError::new(error.status, "sync_frame_invalid", error.message)
        })
}

fn parse_frame(frame: DecodedFrame) -> Result<SyncFrame, NetError> {
    let frame_type = utf8(field(&frame.value, "type")?)?;
    let (limit, schema) = match frame_type.as_str() {
        "ih_have" => (HAVE_LIMIT, have_schema()),
        "ih_pull" => (PULL_LIMIT, pull_schema()),
        "ih_page" => (PAGE_LIMIT, page_schema()),
        _ => {
            return Err(NetError::invalid(
                "sync_frame_invalid",
                "Mensaje inter-hub inválido",
            ));
        }
    };
    if frame.bytes > limit {
        return Err(NetError::new(
            413,
            "sync_frame_too_large",
            "Mensaje inter-hub inválido",
        ));
    }
    validate_shape(&schema, &frame.value)?;
    let channel_id = utf8(field(&frame.value, "channel_id")?)?;
    match frame_type.as_str() {
        "ih_have" => Ok(SyncFrame::Have {
            channel_id,
            last: number(field(&frame.value, "last")?)?,
            positions: match frame.value.get("positions") {
                Some(JsValue::Array(items)) => Some(
                    items
                        .iter()
                        .map(|item| {
                            // A signer that is not text matches none of the local ones.
                            let text = |key| {
                                let found = item.get(key).and_then(JsValue::as_str_units);
                                found.and_then(JsString::to_utf8).unwrap_or_default()
                            };
                            (text("signer"), text("hash"))
                        })
                        .collect(),
                ),
                _ => None,
            },
        }),
        "ih_pull" => Ok(SyncFrame::Pull {
            channel_id,
            after: number(field(&frame.value, "after")?)?,
        }),
        "ih_page" => {
            let JsValue::Array(events) = field(&frame.value, "events")? else {
                return Err(NetError::invalid("sync_frame_invalid", "eventos inválidos"));
            };
            let events = events
                .iter()
                .map(|event| {
                    Ok(PageEvent {
                        seq: number(field(event, "seq")?)?,
                        envelope: field(event, "envelope")?.clone(),
                    })
                })
                .collect::<Result<Vec<_>, NetError>>()?;
            Ok(SyncFrame::Page {
                channel_id,
                cursor: number(field(&frame.value, "cursor")?)?,
                last: number(field(&frame.value, "last")?)?,
                events,
            })
        }
        _ => Err(NetError::invalid(
            "sync_frame_invalid",
            "Mensaje inter-hub inválido",
        )),
    }
}

fn string(value: &str) -> JsValue {
    JsValue::String(value.into())
}

fn pull_value(channel_id: &str, after: u64) -> JsValue {
    JsValue::Object(vec![
        ("type".into(), string("ih_pull")),
        ("channel_id".into(), string(channel_id)),
        ("after".into(), JsValue::Number(after as f64)),
    ])
}

fn page_value(
    voided: Option<u64>,
    channel_id: &str,
    cursor: u64,
    last: u64,
    rows: Vec<StoredEvent>,
) -> JsValue {
    let events = rows
        .into_iter()
        .map(|row| {
            JsValue::Object(vec![
                ("seq".into(), JsValue::Number(row.seq as f64)),
                ("envelope".into(), row.envelope),
            ])
        })
        .collect();
    let mut frame = vec![("type".into(), string("ih_page"))];
    if let Some(seq) = voided {
        frame.push(("voided".into(), JsValue::Number(seq as f64)));
    }
    frame.extend([
        ("channel_id".into(), string(channel_id)),
        ("cursor".into(), JsValue::Number(cursor as f64)),
        ("last".into(), JsValue::Number(last as f64)),
        ("events".into(), JsValue::Array(events)),
    ]);
    JsValue::Object(frame)
}
