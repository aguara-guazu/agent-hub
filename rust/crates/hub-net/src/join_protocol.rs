use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsString, JsValue};

use crate::limits::{JOIN_LIMIT, frame_limit};
use crate::roster::verify_roster;
use crate::schema::{is_uuid, validate_roster, validate_transfer};
use crate::{
    JOIN_ATTEMPTS_PER_CONNECTION, JOIN_ATTEMPTS_PER_MINUTE, JoinTranscript, MemberPort, NetError,
    NetFuture, SendGate, join_proof_v1, join_proof_v2, member_gate, same_proof,
};

pub const INVALID_JOIN_MESSAGE: &str = "Código inválido o revocado, o el hub que creó el canal no respondió a tiempo. Verificá el código y que ese hub esté abierto, y reintentá.";

const V1_ANSWER_MS: i64 = 5_000;
const V2_ANSWER_MS: i64 = 20_000;
const JOIN_TIMEOUT_MS: i64 = hub_contracts::interhub::INTERHUB_JOIN_TIMEOUT_MS as i64;
const JOIN_REDIAL_MS: [i64; 5] = [3_000, 5_000, 8_000, 12_000, 15_000];
const JOIN_REDIAL_GAP_MS: i64 = 1_000;
const TRACKED_PEERS: usize = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinStep {
    Wait,
    /// Look the rendezvous topic up again and resend the unanswered requests.
    Redial,
    Expired,
}

/// Clock of one pending join: overall deadline and the backoff between redials, whose last
/// interval repeats.
#[derive(Clone, Debug)]
pub struct JoinSchedule {
    deadline: i64,
    round: usize,
    next_at: i64,
    redialed_at: i64,
}

impl JoinSchedule {
    pub fn new(now_ms: i64) -> Self {
        Self {
            deadline: now_ms + JOIN_TIMEOUT_MS,
            round: 1,
            next_at: now_ms + JOIN_REDIAL_MS[0],
            redialed_at: now_ms,
        }
    }

    pub fn tick(&mut self, now_ms: i64) -> JoinStep {
        if now_ms >= self.deadline {
            return JoinStep::Expired;
        }
        if now_ms >= self.next_at {
            self.next_at = now_ms + JOIN_REDIAL_MS[self.round.min(JOIN_REDIAL_MS.len() - 1)];
            self.round += 1;
            if self.redial(now_ms) {
                return JoinStep::Redial;
            }
        }
        JoinStep::Wait
    }

    /// Redial asked by a lost connection or a silent peer; at most one per gap.
    pub fn redial(&mut self, now_ms: i64) -> bool {
        if now_ms - self.redialed_at < JOIN_REDIAL_GAP_MS {
            return false;
        }
        self.redialed_at = now_ms;
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinLeader {
    pub id: JsString,
    pub label: JsString,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JoinPeer {
    pub identity: InterhubPeerIdentity,
    pub local_hub_id: String,
    pub local_noise: String,
    pub remote_noise: String,
}

#[derive(Clone, Debug)]
pub struct AdmissionAttempt {
    pub peer: InterhubPeerIdentity,
    pub leader: JoinLeader,
    pub transcript: JoinTranscript,
    pub proof: String,
    pub protocol: u8,
}

impl AdmissionAttempt {
    pub fn proof_valid(&self, key: &Secret) -> Result<bool, NetError> {
        let expected = if self.protocol == 2 {
            join_proof_v2(key, "join2", &self.transcript, None, None)?
        } else {
            join_proof_v1(key, "join", &self.transcript, None)?
        };
        Ok(same_proof(&expected, &self.proof))
    }
}

#[derive(Clone, Debug)]
pub struct AdmissionGrant {
    /// The channel the hub was admitted to.
    pub channel_id: String,
    pub key: Secret,
    pub roster: JsValue,
    /// Read only for a version 2 request; `None` offers no project.
    pub project: Option<JsValue>,
}

/// The `ih_join_result` of a request.
pub struct JoinReply {
    pub frame: JsValue,
    /// For an acceptance: the frame carries the channel and is dropped if the hub is removed
    /// before it leaves the queue.
    pub gate: Option<SendGate>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JoinAccepted {
    pub peer: InterhubPeerIdentity,
    pub roster: JsValue,
    pub project: Option<JsValue>,
    pub legacy: bool,
}

/// Outcome of an `ih_join_result`. Only a malformed or oversized frame is an error, which closes
/// the connection; none of these outcomes does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinResult {
    Accepted {
        legacy: bool,
    },
    /// The join goes on. `ask_again` marks a version 1 shaped refusal of a version 2 request,
    /// which the same peer is asked again right away, in version 1 once `retry_legacy` is set.
    Refused {
        ask_again: bool,
        retry_legacy: bool,
    },
    /// Late, from another peer, of a dropped join or with a wrong proof: the join keeps waiting.
    Ignored,
    /// The answer was good and this hub could not complete the join, which ends with this error.
    Failed(NetError),
}

pub trait AdmissionPort: MemberPort {
    fn admit(&self, attempt: AdmissionAttempt) -> NetFuture<'_, Option<AdmissionGrant>>;
    fn complete(&self, accepted: JoinAccepted) -> NetFuture<'_, ()>;
}

type Refusals = Mutex<HashMap<String, u8>>;

/// One join with one code, held by the caller until it settles. The refusals that lead to the
/// version 1 fallback are counted here; dropping it also voids the answers still in flight.
#[derive(Debug)]
pub struct OutgoingJoin {
    key: Secret,
    refusals: Arc<Refusals>,
}

impl OutgoingJoin {
    pub fn new(key: Secret) -> Self {
        Self {
            key,
            refusals: Arc::default(),
        }
    }
}

#[derive(Clone, Debug)]
struct Pending {
    join: Weak<Refusals>,
    peer_id: String,
    key: Secret,
    transcript: JoinTranscript,
    protocol: u8,
    deadline: i64,
}

pub struct JoinCoordinator<P: AdmissionPort> {
    port: Arc<P>,
    pending: Mutex<HashMap<String, Pending>>,
    /// Requests of the last minute per peer identity, and per open connection.
    recent: Mutex<HashMap<String, Vec<i64>>>,
    connection: Mutex<HashMap<String, u32>>,
}

impl<P: AdmissionPort> JoinCoordinator<P> {
    pub fn new(port: Arc<P>) -> Self {
        Self {
            port,
            pending: Mutex::new(HashMap::new()),
            recent: Mutex::new(HashMap::new()),
            connection: Mutex::new(HashMap::new()),
        }
    }

    fn lock<'a, T>(&self, mutex: &'a Mutex<T>) -> Result<MutexGuard<'a, T>, NetError> {
        mutex
            .lock()
            .map_err(|_| NetError::new(500, "join_state_invalid", "estado de ingreso bloqueado"))
    }

    /// Counts one `ih_join` and tells whether the peer is over either bound.
    fn over_limit(&self, peer_id: &str, now_ms: i64) -> Result<bool, NetError> {
        let mut recent = self.lock(&self.recent)?;
        if recent.len() > TRACKED_PEERS {
            recent.retain(|_, times| times.iter().any(|at| now_ms - at < 60_000));
        }
        let times = recent.entry(peer_id.to_owned()).or_default();
        times.retain(|at| now_ms - at < 60_000);
        times.push(now_ms);
        let per_minute = times.len();
        let mut connections = self.lock(&self.connection)?;
        let per_connection = connections.entry(peer_id.to_owned()).or_insert(0);
        *per_connection = per_connection.saturating_add(1);
        Ok(*per_connection > JOIN_ATTEMPTS_PER_CONNECTION || per_minute > JOIN_ATTEMPTS_PER_MINUTE)
    }

    /// The connection with this peer closed: its per-connection count ends and the requests sent
    /// to it are forgotten. `true` when one was still waiting, so the join should redial.
    pub fn disconnected(&self, peer_id: &str) -> Result<bool, NetError> {
        self.lock(&self.connection)?.remove(peer_id);
        let mut waiting = false;
        self.lock(&self.pending)?.retain(|_, request| {
            let dropped = request.peer_id == peer_id;
            waiting |= dropped && request.join.strong_count() > 0;
            !dropped
        });
        Ok(waiting)
    }

    /// Forgets the requests whose answer time passed and returns the peers to ask again.
    pub fn drop_unanswered(&self, now_ms: i64) -> Result<Vec<String>, NetError> {
        let mut peers = Vec::new();
        self.lock(&self.pending)?.retain(|_, request| {
            if request.join.strong_count() == 0 {
                return false;
            }
            let waiting = now_ms < request.deadline;
            if !waiting {
                peers.push(request.peer_id.clone());
            }
            waiting
        });
        Ok(peers)
    }

    pub fn begin(
        &self,
        join: &OutgoingJoin,
        peer: &JoinPeer,
        leader: JoinLeader,
        request: &str,
        nonce: &str,
        now_ms: i64,
    ) -> Result<JsValue, NetError> {
        validate_request_id(request)?;
        if nonce.len() != 43
            || !nonce
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(NetError::invalid(
                "join_invalid",
                "nonce de ingreso inválido",
            ));
        }
        validate_leader(&leader)?;
        let key = &join.key;
        let protocol = if self
            .lock(&join.refusals)?
            .get(&peer.identity.id)
            .copied()
            .unwrap_or(0)
            >= 2
        {
            1
        } else {
            2
        };
        let transcript = JoinTranscript {
            request: request.to_owned(),
            nonce: nonce.to_owned(),
            joiner: peer.local_hub_id.clone(),
            creator: peer.identity.id.clone(),
            joiner_noise: peer.local_noise.clone(),
            creator_noise: peer.remote_noise.clone(),
        };
        let proof = if protocol == 2 {
            join_proof_v2(key, "join2", &transcript, None, None)?
        } else {
            join_proof_v1(key, "join", &transcript, None)?
        };
        let deadline = now_ms
            + if protocol == 2 {
                V2_ANSWER_MS
            } else {
                V1_ANSWER_MS
            };
        let pending = Pending {
            join: Arc::downgrade(&join.refusals),
            peer_id: peer.identity.id.clone(),
            key: key.clone(),
            transcript,
            protocol,
            deadline,
        };
        if self
            .lock(&self.pending)?
            .insert(request.to_owned(), pending)
            .is_some()
        {
            return Err(NetError::new(
                409,
                "join_duplicate",
                "El pedido de ingreso ya está pendiente",
            ));
        }
        Ok(object(vec![
            ("type", text("ih_join")),
            ("request", text(request)),
            ("nonce", text(nonce)),
            ("proof", text(&proof)),
            (
                "leader",
                object(vec![
                    ("id", JsValue::String(leader.id)),
                    ("label", JsValue::String(leader.label)),
                ]),
            ),
        ]))
    }

    pub async fn handle_request(
        &self,
        peer: &JoinPeer,
        frame: &JsValue,
        bytes: usize,
        now_ms: i64,
    ) -> Result<JoinReply, NetError> {
        if bytes > JOIN_LIMIT {
            return Err(NetError::new(
                413,
                "join_frame_too_large",
                "Mensaje inter-hub inválido",
            ));
        }
        require_type(frame, "ih_join")?;
        strict_keys(frame, &["type", "request", "nonce", "proof", "leader"])?;
        let request = string_field(frame, "request")?;
        validate_request_id(&request)?;
        let nonce = string_field(frame, "nonce")?;
        if nonce.len() != 43
            || !nonce
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(NetError::invalid(
                "join_invalid",
                "nonce de ingreso inválido",
            ));
        }
        let proof = string_field(frame, "proof")?;
        if !valid_hex_64(&proof) {
            return Err(NetError::invalid(
                "join_invalid",
                "prueba de ingreso inválida",
            ));
        }
        let leader_value = field(frame, "leader")?;
        strict_keys(leader_value, &["id", "label"])?;
        let leader = JoinLeader {
            id: units_field(leader_value, "id")?,
            label: units_field(leader_value, "label")?,
        };
        validate_leader(&leader)?;
        if self.over_limit(&peer.identity.id, now_ms)? {
            return Ok(JoinReply {
                frame: refusal(&request),
                gate: None,
            });
        }
        let transcript = JoinTranscript {
            request: request.clone(),
            nonce,
            joiner: peer.identity.id.clone(),
            creator: peer.local_hub_id.clone(),
            joiner_noise: peer.remote_noise.clone(),
            creator_noise: peer.local_noise.clone(),
        };
        let mut protocol = 2;
        let mut grant = self
            .port
            .admit(AdmissionAttempt {
                peer: peer.identity.clone(),
                leader: leader.clone(),
                transcript: transcript.clone(),
                proof: proof.clone(),
                protocol,
            })
            .await
            .unwrap_or(None);
        if grant.is_none() {
            protocol = 1;
            grant = self
                .port
                .admit(AdmissionAttempt {
                    peer: peer.identity.clone(),
                    leader,
                    transcript: transcript.clone(),
                    proof,
                    protocol,
                })
                .await
                .unwrap_or(None);
        }
        let mut gate = None;
        let response = if let Some(grant) = grant {
            gate = Some(member_gate(
                Arc::clone(&self.port),
                &grant.channel_id,
                &peer.identity.id,
            ));
            if protocol == 2 {
                let project = grant
                    .project
                    .unwrap_or_else(|| object(vec![("status", text("none"))]));
                let proof = join_proof_v2(
                    &grant.key,
                    "accept2",
                    &transcript,
                    Some(&grant.roster),
                    Some(&project),
                )?;
                object(vec![
                    ("type", text("ih_join_result")),
                    ("request", text(&request)),
                    ("version", JsValue::Number(2.0)),
                    ("ok", JsValue::Bool(true)),
                    ("proof", text(&proof)),
                    ("roster", grant.roster),
                    ("project", project),
                ])
            } else {
                let proof = join_proof_v1(&grant.key, "accept", &transcript, Some(&grant.roster))?;
                object(vec![
                    ("type", text("ih_join_result")),
                    ("request", text(&request)),
                    ("ok", JsValue::Bool(true)),
                    ("proof", text(&proof)),
                    ("roster", grant.roster),
                ])
            }
        } else {
            refusal(&request)
        };
        Ok(JoinReply {
            frame: response,
            gate,
        })
    }

    pub async fn handle_result(
        &self,
        peer: &JoinPeer,
        frame: &JsValue,
        bytes: usize,
        now_ms: i64,
    ) -> Result<JoinResult, NetError> {
        require_type(frame, "ih_join_result")?;
        if frame_limit(frame).is_none_or(|limit| bytes > limit) {
            return Err(NetError::new(
                413,
                "join_frame_too_large",
                "Mensaje inter-hub inválido",
            ));
        }
        let answer = JoinAnswer::parse(frame)?;
        let Some(pending) = self
            .lock(&self.pending)?
            .get(&answer.request)
            .filter(|pending| pending.peer_id == peer.identity.id)
            .cloned()
        else {
            return Ok(JoinResult::Ignored);
        };
        self.lock(&self.pending)?.remove(&answer.request);
        let Some(refusals) = pending.join.upgrade() else {
            return Ok(JoinResult::Ignored);
        };
        if now_ms > pending.deadline {
            return Ok(JoinResult::Ignored);
        }
        let Some((proof, roster)) = answer.grant else {
            let ask_again = pending.protocol == 2 && !answer.version_two;
            let mut retry_legacy = false;
            if ask_again {
                let mut refusals = self.lock(&refusals)?;
                let count = refusals.entry(peer.identity.id.clone()).or_insert(0);
                *count = count.saturating_add(1);
                retry_legacy = *count >= 2;
            }
            return Ok(JoinResult::Refused {
                ask_again,
                retry_legacy,
            });
        };
        if answer.version_two != (pending.protocol == 2) {
            return Ok(JoinResult::Ignored);
        }
        let expected = match &answer.project {
            Some(project) => join_proof_v2(
                &pending.key,
                "accept2",
                &pending.transcript,
                Some(&roster),
                Some(project),
            )?,
            None => join_proof_v1(&pending.key, "accept", &pending.transcript, Some(&roster))?,
        };
        if !same_proof(&expected, &proof) {
            return Ok(JoinResult::Ignored);
        }
        let legacy = !answer.version_two;
        if let Err(error) = verify_roster(&roster, &peer.identity, &peer.local_hub_id, now_ms) {
            return Ok(JoinResult::Failed(error));
        }
        let completed = self
            .port
            .complete(JoinAccepted {
                peer: peer.identity.clone(),
                roster,
                project: answer.project,
                legacy,
            })
            .await;
        Ok(match completed {
            Ok(()) => JoinResult::Accepted { legacy },
            Err(error) => JoinResult::Failed(error),
        })
    }
}

/// An `ih_join_result` with the shape 1.0.x accepts, before it is matched with a request.
struct JoinAnswer {
    request: String,
    version_two: bool,
    /// Proof and roster of an acceptance; `None` for a refusal.
    grant: Option<(String, JsValue)>,
    project: Option<JsValue>,
}

impl JoinAnswer {
    fn parse(frame: &JsValue) -> Result<Self, NetError> {
        let request = string_field(frame, "request")?;
        validate_request_id(&request)?;
        let version_two = matches!(frame.get("version"), Some(JsValue::Number(2.0)));
        let ok = bool_field(frame, "ok")?;
        let mut keys = vec!["type", "request", "ok"];
        if version_two {
            keys.push("version");
        }
        if ok {
            keys.extend(["proof", "roster"]);
            if version_two {
                keys.push("project");
            }
        }
        strict_keys(frame, &keys)?;
        let mut answer = Self {
            request,
            version_two,
            grant: None,
            project: None,
        };
        if ok {
            let proof = string_field(frame, "proof")?;
            if proof.len() != 64
                || !proof
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(NetError::invalid("join_invalid", "proof inválido"));
            }
            let roster = field(frame, "roster")?;
            validate_roster(roster)?;
            answer.grant = Some((proof, roster.clone()));
            if version_two {
                let project = field(frame, "project")?;
                validate_transfer(project)?;
                answer.project = Some(with_default_proofs(project.clone()));
            }
        }
        Ok(answer)
    }
}

/// `invitationSchema` of 1.0.x fills in `proofs`, and the answer is proven over the filled form.
fn with_default_proofs(mut project: JsValue) -> JsValue {
    if let JsValue::Object(entries) = &mut project {
        for (key, value) in entries.iter_mut() {
            if key.to_utf8().as_deref() == Some("packet")
                && value.get("proofs").is_none()
                && let JsValue::Object(packet) = value
            {
                packet.push(("proofs".into(), JsValue::Array(Vec::new())));
            }
        }
    }
    project
}

fn refusal(request: &str) -> JsValue {
    object(vec![
        ("type", text("ih_join_result")),
        ("request", text(request)),
        ("ok", JsValue::Bool(false)),
    ])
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

fn field<'a>(value: &'a JsValue, name: &str) -> Result<&'a JsValue, NetError> {
    value
        .get(name)
        .ok_or_else(|| NetError::invalid("join_invalid", format!("falta {name}")))
}

fn string_field(value: &JsValue, name: &str) -> Result<String, NetError> {
    field(value, name)?
        .as_str_units()
        .and_then(JsString::to_utf8)
        .ok_or_else(|| NetError::invalid("join_invalid", format!("{name} inválido")))
}

fn units_field(value: &JsValue, name: &str) -> Result<JsString, NetError> {
    field(value, name)?
        .as_str_units()
        .cloned()
        .ok_or_else(|| NetError::invalid("join_invalid", format!("{name} inválido")))
}

fn bool_field(value: &JsValue, name: &str) -> Result<bool, NetError> {
    match field(value, name)? {
        JsValue::Bool(value) => Ok(*value),
        _ => Err(NetError::invalid(
            "join_invalid",
            format!("{name} inválido"),
        )),
    }
}

fn require_type(value: &JsValue, expected: &str) -> Result<(), NetError> {
    if string_field(value, "type")? == expected {
        Ok(())
    } else {
        Err(NetError::invalid("join_invalid", "tipo de frame inválido"))
    }
}

fn strict_keys(value: &JsValue, allowed: &[&str]) -> Result<(), NetError> {
    let JsValue::Object(entries) = value else {
        return Err(NetError::invalid("join_invalid", "se esperaba un objeto"));
    };
    if entries.iter().all(|(key, _)| {
        key.to_utf8()
            .is_some_and(|key| allowed.contains(&key.as_str()))
    }) {
        Ok(())
    } else {
        Err(NetError::invalid(
            "join_invalid",
            "campo de ingreso desconocido",
        ))
    }
}

fn validate_request_id(value: &str) -> Result<(), NetError> {
    if is_uuid(value) {
        Ok(())
    } else {
        Err(NetError::invalid("join_invalid", "request inválido"))
    }
}

fn validate_leader(leader: &JoinLeader) -> Result<(), NetError> {
    if (1..=200).contains(&leader.id.units().len())
        && (1..=200).contains(&leader.label.units().len())
    {
        Ok(())
    } else {
        Err(NetError::invalid("join_invalid", "líder inválido"))
    }
}

fn valid_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
