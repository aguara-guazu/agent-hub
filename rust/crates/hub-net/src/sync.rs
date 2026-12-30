use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::schema::{self, Schema};
use hub_js::{JsString, JsValue, KeyOrder, canonical};

use crate::{
    DecodedFrame, NetError, NetFuture, VerifiedEnvelope, authenticate_envelope, inspect_envelope,
};

const HAVE_LIMIT: usize = 128_000;
const PULL_LIMIT: usize = 1_024;
const PAGE_LIMIT: usize = 2_000_000;
const PAGE_EVENTS: usize = 50;
const PAGE_BYTES: usize = 1_000_000;

type PendingKey = (String, String);
type PendingMap = HashMap<PendingKey, u64>;

#[derive(Clone, Debug, PartialEq)]
pub struct StoredEvent {
    pub seq: u64,
    pub envelope: JsValue,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CommitEvent {
    pub peer_id: String,
    pub channel_id: String,
    pub remote_seq: u64,
    pub envelope: VerifiedEnvelope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitResult {
    pub stored: bool,
    pub local_seq: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SyncOutcome {
    pub replies: Vec<JsValue>,
    pub committed: Vec<CommitResult>,
}

pub trait SyncStore: Send + Sync + 'static {
    fn local_hub_id(&self) -> NetFuture<'_, String>;
    fn is_member<'a>(&'a self, channel_id: &'a str, hub_id: &'a str) -> NetFuture<'a, bool>;
    fn cursor<'a>(&'a self, peer_id: &'a str, channel_id: &'a str) -> NetFuture<'a, u64>;
    fn last_sequence<'a>(&'a self, channel_id: &'a str) -> NetFuture<'a, u64>;
    fn page<'a>(
        &'a self,
        channel_id: &'a str,
        after: u64,
        limit: usize,
        max_bytes: usize,
    ) -> NetFuture<'a, Vec<StoredEvent>>;
    fn origin_identity<'a>(
        &'a self,
        channel_id: &'a str,
        origin_hub_id: &'a str,
    ) -> NetFuture<'a, Option<InterhubPeerIdentity>>;

    /// One transaction must insert the verified event and advance this peer's cursor.
    /// On any error neither change may be visible.
    fn commit_event_and_cursor(&self, command: CommitEvent) -> NetFuture<'_, CommitResult>;

    fn commit_cursor<'a>(
        &'a self,
        peer_id: &'a str,
        channel_id: &'a str,
        cursor: u64,
    ) -> NetFuture<'a, ()>;
}

pub struct SyncEngine<S: SyncStore> {
    store: Arc<S>,
    pending: Mutex<PendingMap>,
}

impl<S: SyncStore> SyncEngine<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self {
            store,
            pending: Mutex::new(HashMap::new()),
        }
    }

    fn pending_lock(&self) -> Result<std::sync::MutexGuard<'_, PendingMap>, NetError> {
        self.pending
            .lock()
            .map_err(|_| NetError::new(500, "sync_state_invalid", "estado de sync bloqueado"))
    }

    pub async fn handle(
        &self,
        peer: &InterhubPeerIdentity,
        frame: DecodedFrame,
    ) -> Result<SyncOutcome, NetError> {
        match parse_frame(frame)? {
            SyncFrame::Have { channel_id, last } => {
                let local = self.store.local_hub_id().await?;
                if !self.store.is_member(&channel_id, &local).await?
                    || !self.store.is_member(&channel_id, &peer.id).await?
                {
                    return Ok(SyncOutcome::default());
                }
                let mut after = self.store.cursor(&peer.id, &channel_id).await?;
                let key = (peer.id.clone(), channel_id.clone());
                if last < after {
                    self.store.commit_cursor(&peer.id, &channel_id, 0).await?;
                    after = 0;
                }
                let replies = if last > after {
                    self.pending_lock()?.insert(key, after);
                    vec![pull_value(&channel_id, after)]
                } else {
                    self.pending_lock()?.remove(&key);
                    Vec::new()
                };
                Ok(SyncOutcome {
                    replies,
                    committed: Vec::new(),
                })
            }
            SyncFrame::Pull { channel_id, after } => {
                let local = self.store.local_hub_id().await?;
                let allowed = self.store.is_member(&channel_id, &local).await?
                    && self.store.is_member(&channel_id, &peer.id).await?;
                let rows = if allowed {
                    self.store
                        .page(&channel_id, after, PAGE_EVENTS, PAGE_BYTES)
                        .await?
                } else {
                    Vec::new()
                };
                let cursor = rows.last().map_or(after, |row| row.seq);
                let last = if allowed {
                    self.store.last_sequence(&channel_id).await?
                } else {
                    after
                };
                Ok(SyncOutcome {
                    replies: vec![page_value(&channel_id, cursor, last, &rows)],
                    committed: Vec::new(),
                })
            }
            SyncFrame::Page {
                channel_id,
                cursor: page_cursor,
                last,
                events,
            } => {
                let local = self.store.local_hub_id().await?;
                if !self.store.is_member(&channel_id, &local).await?
                    || !self.store.is_member(&channel_id, &peer.id).await?
                {
                    return Err(NetError::new(
                        403,
                        "channel_forbidden",
                        "El peer no pertenece al canal",
                    ));
                }
                let before = self.store.cursor(&peer.id, &channel_id).await?;
                let key = (peer.id.clone(), channel_id.clone());
                if self.pending_lock()?.get(&key).copied() != Some(before) {
                    return Err(NetError::invalid(
                        "sync_page_unrequested",
                        "Página inter-hub no solicitada",
                    ));
                }
                if page_cursor < before || last < page_cursor {
                    return Err(NetError::invalid(
                        "sync_frame_invalid",
                        "Cursor inter-hub inválido",
                    ));
                }
                let mut accepted_cursor = before;
                let mut committed = Vec::new();
                for event in events {
                    if event.seq <= accepted_cursor || event.seq > page_cursor {
                        return Err(NetError::invalid(
                            "sync_frame_invalid",
                            "Página inter-hub inválida",
                        ));
                    }
                    let envelope_bytes = canonical(&event.envelope, KeyOrder::CodeUnits).len();
                    let inspected = inspect_envelope(&event.envelope, envelope_bytes)?;
                    if inspected.channel_id != channel_id {
                        return Err(NetError::invalid(
                            "envelope_invalid",
                            "El evento pertenece a otro canal",
                        ));
                    }
                    let origin = self
                        .store
                        .origin_identity(&channel_id, &inspected.origin_hub_id)
                        .await?
                        .ok_or_else(|| {
                            NetError::new(
                                403,
                                "origin_forbidden",
                                "El origen del evento no pertenece al canal",
                            )
                        })?;
                    let envelope = authenticate_envelope(inspected, &origin)?;
                    let result = self
                        .store
                        .commit_event_and_cursor(CommitEvent {
                            peer_id: peer.id.clone(),
                            channel_id: channel_id.clone(),
                            remote_seq: event.seq,
                            envelope,
                        })
                        .await?;
                    accepted_cursor = event.seq;
                    if result.stored {
                        committed.push(result);
                    }
                }
                if page_cursor != accepted_cursor {
                    return Err(NetError::invalid(
                        "sync_frame_invalid",
                        "La página avanzó sin eventos verificados",
                    ));
                }
                let replies = if last > page_cursor {
                    self.pending_lock()?.insert(key, page_cursor);
                    vec![pull_value(&channel_id, page_cursor)]
                } else {
                    self.pending_lock()?.remove(&key);
                    Vec::new()
                };
                Ok(SyncOutcome { replies, committed })
            }
        }
    }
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
        ("positions", schema::any().optional()),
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

fn page_value(channel_id: &str, cursor: u64, last: u64, rows: &[StoredEvent]) -> JsValue {
    let events = rows
        .iter()
        .map(|row| {
            JsValue::Object(vec![
                ("seq".into(), JsValue::Number(row.seq as f64)),
                ("envelope".into(), row.envelope.clone()),
            ])
        })
        .collect();
    JsValue::Object(vec![
        ("type".into(), string("ih_page")),
        ("channel_id".into(), string(channel_id)),
        ("cursor".into(), JsValue::Number(cursor as f64)),
        ("last".into(), JsValue::Number(last as f64)),
        ("events".into(), JsValue::Array(events)),
    ])
}
