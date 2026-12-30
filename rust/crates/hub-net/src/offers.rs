//! Project offers between member hubs (`ih_project_offer`, `ih_project_result`) and their retries.
//!
//! The port owns every decision and every stored attempt. The coordinator keeps only the offers
//! sent by this process, which bind each answer to its request.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::schema::{self, Schema};
use hub_js::{JsString, JsValue, parse_date};

use crate::limits::check_frame;
use crate::{NetError, NetFuture, SendGate, digest, validate_invitation};

/// Time an unanswered offer can still be matched with its result.
pub const OFFER_REQUEST_TTL_MS: i64 = 600_000;
/// Longest wait before the same member is offered a project again.
pub const OFFER_BACKOFF_MAX_MS: i64 = 3_600_000;

const OFFER_BACKOFF_SECONDS: i64 = 15;
const MESSAGE_UNITS: usize = 300;
const REJECTED_MESSAGE: &str = "La oferta de proyecto no corresponde a este canal.";
const PENDING_MESSAGE: &str = "No se pudo importar el proyecto compartido; se reintentará.";

/// Instant before which a member is not offered again, set when the offer is claimed.
/// `prior_attempts` is the count before this one.
pub fn offer_retry_at_ms(prior_attempts: u32, now_ms: i64) -> i64 {
    let seconds =
        (OFFER_BACKOFF_SECONDS << prior_attempts.min(8)).min(OFFER_BACKOFF_MAX_MS / 1_000);
    now_ms + seconds * 1_000
}

/// Retry instant to store once a member answers; `scheduled_ms` is the one set by the claim.
/// An accepted offer also resets the attempt count and is not repeated for that policy.
pub fn offer_answered_retry_at_ms(
    status: OfferStatus,
    scheduled_ms: i64,
    now_ms: i64,
) -> Option<i64> {
    match status {
        OfferStatus::Accepted => None,
        OfferStatus::Pending => Some(scheduled_ms),
        OfferStatus::Rejected => Some(now_ms + OFFER_BACKOFF_MAX_MS),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferStatus {
    Accepted,
    Pending,
    Rejected,
}

impl OfferStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Pending => "pending",
            Self::Rejected => "rejected",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::Accepted, Self::Pending, Self::Rejected]
            .into_iter()
            .find(|status| status.as_str() == value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferTarget {
    pub channel_id: String,
    pub hub_id: String,
}

/// `packet` is an invitation that only lives in memory and on the authenticated connection.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectOffer {
    pub request: String,
    pub channel_id: String,
    pub project_id: String,
    pub policy_hash: String,
    pub packet: JsValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferOutcome {
    pub status: OfferStatus,
    pub message: Option<JsString>,
}

/// Answer that matched an offer of this process. Remote free text is not part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferAnswer {
    pub request: String,
    pub channel_id: String,
    pub hub_id: String,
    pub project_id: String,
    pub policy_hash: String,
    pub status: OfferStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutgoingOffer {
    pub hub_id: String,
    pub channel_id: String,
    pub request: String,
    pub frame: JsValue,
}

pub trait OfferPort: Send + Sync + 'static {
    fn local_hub_id(&self) -> NetFuture<'_, String>;
    /// Current membership in a live inter-hub channel; never cached by the caller.
    fn is_member<'a>(&'a self, channel_id: &'a str, hub_id: &'a str) -> NetFuture<'a, bool>;
    fn channel_creator<'a>(&'a self, channel_id: &'a str) -> NetFuture<'a, Option<String>>;

    /// Creator side: members that qualify for an offer at `now_ms`.
    fn pending_offers(&self, now_ms: i64) -> NetFuture<'_, Vec<OfferTarget>>;
    /// Creator side: claims the attempt atomically (see `offer_retry_at_ms`) and builds the
    /// package from the current policy, or `None` when the member no longer qualifies.
    fn build_offer<'a>(
        &'a self,
        target: &'a OfferTarget,
        now_ms: i64,
    ) -> NetFuture<'a, Option<ProjectOffer>>;
    /// Creator side: stores the answer if it matches an offer still awaiting one, from a member
    /// that has not been removed (see `offer_answered_retry_at_ms`).
    fn record_offer_result(&self, answer: OfferAnswer, now_ms: i64) -> NetFuture<'_, ()>;
    /// Joiner side: imports the offered package.
    fn accept_offer(
        &self,
        offer: ProjectOffer,
        creator: InterhubPeerIdentity,
    ) -> NetFuture<'_, OfferOutcome>;
}

struct Sent {
    channel_id: String,
    hub_id: String,
    project_id: String,
    policy_hash: String,
    at: i64,
}

pub struct OfferCoordinator<P: OfferPort> {
    port: Arc<P>,
    sent: Mutex<HashMap<String, Sent>>,
}

impl<P: OfferPort> OfferCoordinator<P> {
    pub fn new(port: Arc<P>) -> Self {
        Self {
            port,
            sent: Mutex::new(HashMap::new()),
        }
    }

    fn sent(&self) -> Result<MutexGuard<'_, HashMap<String, Sent>>, NetError> {
        self.sent
            .lock()
            .map_err(|_| NetError::new(500, "offer_state_invalid", "estado de ofertas bloqueado"))
    }

    /// Forgets the offers in flight, when the network stops.
    pub fn reset(&self) -> Result<(), NetError> {
        self.sent()?.clear();
        Ok(())
    }

    /// Offers to send to the connected member hubs now. A member whose package cannot be built
    /// is skipped until the port reports it again.
    pub async fn due(
        &self,
        connected: &[String],
        now_ms: i64,
    ) -> Result<Vec<OutgoingOffer>, NetError> {
        let targets = self.port.pending_offers(now_ms).await?;
        self.sent()?
            .retain(|_, entry| now_ms - entry.at <= OFFER_REQUEST_TTL_MS);
        let mut offers = Vec::new();
        for target in targets {
            if !connected.contains(&target.hub_id) {
                continue;
            }
            let Ok(Some(offer)) = self.port.build_offer(&target, now_ms).await else {
                continue;
            };
            self.sent()?.insert(
                offer.request.clone(),
                Sent {
                    channel_id: offer.channel_id.clone(),
                    hub_id: target.hub_id.clone(),
                    project_id: offer.project_id.clone(),
                    policy_hash: offer.policy_hash.clone(),
                    at: now_ms,
                },
            );
            offers.push(OutgoingOffer {
                hub_id: target.hub_id,
                channel_id: offer.channel_id.clone(),
                request: offer.request.clone(),
                frame: object(vec![
                    ("type", text("ih_project_offer")),
                    ("request", text(&offer.request)),
                    ("channel_id", text(&offer.channel_id)),
                    ("project_id", text(&offer.project_id)),
                    ("policy_hash", text(&offer.policy_hash)),
                    ("packet", offer.packet),
                ]),
            });
        }
        Ok(offers)
    }

    pub fn send_failed(&self, request: &str) -> Result<(), NetError> {
        self.sent()?.remove(request);
        Ok(())
    }

    /// Gate for the queued offer: it is dropped if either side stopped being a member.
    pub fn gate(&self, channel_id: &str, hub_id: &str) -> SendGate {
        let port = Arc::clone(&self.port);
        let (channel_id, hub_id) = (channel_id.to_owned(), hub_id.to_owned());
        Arc::new(move || {
            let port = Arc::clone(&port);
            let (channel_id, hub_id) = (channel_id.clone(), hub_id.clone());
            Box::pin(async move {
                let local = port.local_hub_id().await?;
                Ok(port.is_member(&channel_id, &local).await?
                    && port.is_member(&channel_id, &hub_id).await?)
            })
        })
    }

    /// Joiner side. Only the creator of a channel this hub belongs to may offer its project, and
    /// the package must list both hubs as active in the announced policy. Returns the answer.
    pub async fn handle_offer(
        &self,
        peer: &InterhubPeerIdentity,
        frame: &JsValue,
        bytes: usize,
        now_ms: i64,
    ) -> Result<JsValue, NetError> {
        check_frame(frame, bytes)?;
        shape(&offer_schema(), frame, &["packet"])?;
        let offer = ProjectOffer {
            request: field(frame, "request")?,
            channel_id: field(frame, "channel_id")?,
            project_id: field(frame, "project_id")?,
            policy_hash: field(frame, "policy_hash")?,
            packet: parsed_packet(frame)?,
        };
        let local = self.port.local_hub_id().await?;
        let creator = self.port.channel_creator(&offer.channel_id).await?;
        let valid = creator.as_deref() == Some(peer.id.as_str())
            && package_admits(&offer, &local, &peer.id, now_ms)
            && self.port.is_member(&offer.channel_id, &local).await?
            && self.port.is_member(&offer.channel_id, &peer.id).await?;
        let answer = |status: OfferStatus, message: Option<JsString>| {
            let mut entries = vec![
                ("type", text("ih_project_result")),
                ("request", text(&offer.request)),
                ("channel_id", text(&offer.channel_id)),
                ("project_id", text(&offer.project_id)),
                ("policy_hash", text(&offer.policy_hash)),
                ("status", text(status.as_str())),
            ];
            if let Some(message) = message.filter(|message| !message.units().is_empty()) {
                let units = message.units();
                entries.push((
                    "message",
                    JsValue::String(JsString::from_units(
                        units[..units.len().min(MESSAGE_UNITS)].to_vec(),
                    )),
                ));
            }
            object(entries)
        };
        if !valid {
            return Ok(answer(OfferStatus::Rejected, Some(REJECTED_MESSAGE.into())));
        }
        let outcome = self
            .port
            .accept_offer(offer.clone(), peer.clone())
            .await
            .unwrap_or_else(|_| OfferOutcome {
                status: OfferStatus::Pending,
                message: Some(PENDING_MESSAGE.into()),
            });
        Ok(answer(outcome.status, outcome.message))
    }

    /// Creator side. A result that does not match the offer sent to this peer is ignored.
    pub async fn handle_result(
        &self,
        peer: &InterhubPeerIdentity,
        frame: &JsValue,
        bytes: usize,
        now_ms: i64,
    ) -> Result<bool, NetError> {
        check_frame(frame, bytes)?;
        shape(&result_schema(), frame, &[])?;
        let status = OfferStatus::parse(&field(frame, "status")?)
            .ok_or_else(|| invalid("status inválido"))?;
        let answer = OfferAnswer {
            request: field(frame, "request")?,
            channel_id: field(frame, "channel_id")?,
            hub_id: peer.id.clone(),
            project_id: field(frame, "project_id")?,
            policy_hash: field(frame, "policy_hash")?,
            status,
        };
        {
            let mut sent = self.sent()?;
            let matches = sent.get(&answer.request).is_some_and(|entry| {
                entry.hub_id == answer.hub_id
                    && entry.channel_id == answer.channel_id
                    && entry.project_id == answer.project_id
                    && entry.policy_hash == answer.policy_hash
            });
            if !matches {
                return Ok(false);
            }
            sent.remove(&answer.request);
        }
        self.port.record_offer_result(answer, now_ms).await?;
        Ok(true)
    }
}

/// The package as `invitationSchema` returns it: `proofs` defaults to an empty list.
fn parsed_packet(frame: &JsValue) -> Result<JsValue, NetError> {
    let mut packet = frame
        .get("packet")
        .cloned()
        .ok_or_else(|| invalid("falta packet"))?;
    validate_invitation(&packet)?;
    if packet.get("proofs").is_none()
        && let JsValue::Object(entries) = &mut packet
    {
        entries.push(("proofs".into(), JsValue::Array(Vec::new())));
    }
    Ok(packet)
}

fn package_admits(offer: &ProjectOffer, local: &str, peer: &str, now_ms: i64) -> bool {
    let genesis = offer
        .packet
        .get("genesis")
        .and_then(|genesis| genesis.get("id"));
    let Some(JsValue::Array(policies)) = offer.packet.get("policies") else {
        return false;
    };
    let Some(latest) = policies.last() else {
        return false;
    };
    let Some(JsValue::Array(members)) = latest.get("members") else {
        return false;
    };
    let active = |hub: &str| {
        members
            .iter()
            .find(|member| {
                member
                    .get("identity")
                    .and_then(|identity| identity.get("id"))
                    .is_some_and(|id| is_text(id, hub))
            })
            .is_some_and(|member| {
                matches!(member.get("revoked"), Some(JsValue::Bool(false)))
                    && (member
                        .get("role")
                        .is_some_and(|role| is_text(role, "owner"))
                        || member
                            .get("expires_at")
                            .and_then(JsValue::as_str_units)
                            .and_then(JsString::to_utf8)
                            .and_then(|expires| parse_date(&expires))
                            .is_some_and(|expires| expires > now_ms))
            })
    };
    genesis.is_some_and(|id| is_text(id, &offer.project_id))
        && digest(latest) == offer.policy_hash
        && active(local)
        && active(peer)
}

fn is_text(value: &JsValue, expected: &str) -> bool {
    value
        .as_str_units()
        .and_then(JsString::to_utf8)
        .is_some_and(|value| value == expected)
}

fn hex64() -> Schema {
    schema::string().regex("^[a-f0-9]{64}$")
}

fn offer_schema() -> Schema {
    schema::object(vec![
        ("type", schema::one_of(&["ih_project_offer"])),
        ("request", schema::string().uuid()),
        ("channel_id", schema::string().uuid()),
        ("project_id", schema::string().uuid()),
        ("policy_hash", hex64()),
        ("packet", schema::any()),
    ])
    .strict()
}

fn result_schema() -> Schema {
    schema::object(vec![
        ("type", schema::one_of(&["ih_project_result"])),
        ("request", schema::string().uuid()),
        ("channel_id", schema::string().uuid()),
        ("project_id", schema::string().uuid()),
        ("policy_hash", hex64()),
        (
            "status",
            schema::one_of(&["accepted", "pending", "rejected"]),
        ),
        ("message", schema::string().max(500).optional()),
    ])
    .strict()
}

/// Checks the frame shape on a copy without the `opaque` fields, which are validated apart.
fn shape(schema: &Schema, frame: &JsValue, opaque: &[&str]) -> Result<(), NetError> {
    let mut copy = frame.clone();
    if let JsValue::Object(entries) = &mut copy {
        for (key, value) in entries.iter_mut() {
            if opaque
                .iter()
                .any(|name| key.to_utf8().as_deref() == Some(*name))
            {
                *value = JsValue::Null;
            }
        }
    }
    schema
        .parse(Some(&copy.to_serde()))
        .map(|_| ())
        .map_err(|failure| {
            let error = hub_contracts::ContractError::from(failure);
            NetError::new(error.status, "frame_invalid", error.message)
        })
}

fn field(value: &JsValue, name: &str) -> Result<String, NetError> {
    value
        .get(name)
        .and_then(JsValue::as_str_units)
        .and_then(JsString::to_utf8)
        .ok_or_else(|| invalid(&format!("{name} inválido")))
}

fn invalid(message: &str) -> NetError {
    NetError::invalid("frame_invalid", message.to_owned())
}

fn object(entries: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}
