use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsString, JsValue};

use crate::{JoinTranscript, NetError, NetFuture, join_proof_v1, join_proof_v2, same_proof};

pub const INVALID_JOIN_MESSAGE: &str = "Código inválido o revocado, o el hub que creó el canal no respondió a tiempo. Verificá el código y que ese hub esté abierto, y reintentá.";

const V1_ANSWER_MS: i64 = 5_000;
const V2_ANSWER_MS: i64 = 20_000;
const JOIN_FRAME_LIMIT: usize = 4_096;
const RESULT_FRAME_LIMIT: usize = 262_144;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinLeader {
    pub id: String,
    pub label: String,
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
    pub key: Secret,
    pub roster: JsValue,
    pub project: Option<JsValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JoinAccepted {
    pub peer: InterhubPeerIdentity,
    pub roster: JsValue,
    pub project: Option<JsValue>,
    pub legacy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinResult {
    Accepted { legacy: bool },
    Refused { retry_legacy: bool },
}

pub trait AdmissionPort: Send + Sync + 'static {
    fn admit(&self, attempt: AdmissionAttempt) -> NetFuture<'_, Option<AdmissionGrant>>;
    fn complete(&self, accepted: JoinAccepted) -> NetFuture<'_, ()>;
}

#[derive(Clone, Debug)]
struct Pending {
    peer_id: String,
    key: Secret,
    transcript: JoinTranscript,
    protocol: u8,
    deadline: i64,
}

pub struct JoinCoordinator<P: AdmissionPort> {
    port: Arc<P>,
    pending: Mutex<HashMap<String, Pending>>,
    responses: Mutex<HashMap<(String, String), JsValue>>,
    refusals: Mutex<HashMap<String, u8>>,
}

impl<P: AdmissionPort> JoinCoordinator<P> {
    pub fn new(port: Arc<P>) -> Self {
        Self {
            port,
            pending: Mutex::new(HashMap::new()),
            responses: Mutex::new(HashMap::new()),
            refusals: Mutex::new(HashMap::new()),
        }
    }

    fn lock<'a, T>(&self, mutex: &'a Mutex<T>) -> Result<MutexGuard<'a, T>, NetError> {
        mutex
            .lock()
            .map_err(|_| NetError::new(500, "join_state_invalid", "estado de ingreso bloqueado"))
    }

    pub fn begin(
        &self,
        peer: &JoinPeer,
        key: &Secret,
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
        let protocol = if self
            .lock(&self.refusals)?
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
                    ("id", text(&leader.id)),
                    ("label", text(&leader.label)),
                ]),
            ),
        ]))
    }

    pub async fn handle_request(
        &self,
        peer: &JoinPeer,
        frame: &JsValue,
        bytes: usize,
        _now_ms: i64,
    ) -> Result<JsValue, NetError> {
        if bytes > JOIN_FRAME_LIMIT {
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
            id: string_field(leader_value, "id")?,
            label: string_field(leader_value, "label")?,
        };
        validate_leader(&leader)?;
        let cache_key = (peer.identity.id.clone(), request.clone());
        if let Some(response) = self.lock(&self.responses)?.get(&cache_key).cloned() {
            return Ok(response);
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
            .await?;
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
                .await?;
        }
        let response = if let Some(grant) = grant {
            if protocol == 2 {
                let project = grant.project.unwrap_or(JsValue::Null);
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
            object(vec![
                ("type", text("ih_join_result")),
                ("request", text(&request)),
                ("ok", JsValue::Bool(false)),
            ])
        };
        self.lock(&self.responses)?
            .insert(cache_key, response.clone());
        Ok(response)
    }

    pub async fn handle_result(
        &self,
        peer: &JoinPeer,
        frame: &JsValue,
        bytes: usize,
        now_ms: i64,
    ) -> Result<JoinResult, NetError> {
        require_type(frame, "ih_join_result")?;
        let request = string_field(frame, "request")?;
        let pending = self
            .lock(&self.pending)?
            .get(&request)
            .cloned()
            .ok_or_else(|| {
                NetError::invalid("join_result_unexpected", "Respuesta de ingreso inesperada")
            })?;
        if pending.peer_id != peer.identity.id {
            return Err(NetError::new(
                403,
                "join_peer_mismatch",
                "La respuesta llegó desde otro peer",
            ));
        }
        if now_ms > pending.deadline {
            self.lock(&self.pending)?.remove(&request);
            return Err(NetError::new(
                408,
                "join_timeout",
                "El ingreso venció antes de la respuesta",
            ));
        }
        let version = optional_number(frame, "version")?;
        let limit = if version == Some(2) {
            crate::MAX_FRAME
        } else {
            RESULT_FRAME_LIMIT
        };
        if bytes > limit {
            return Err(NetError::new(
                413,
                "join_frame_too_large",
                "Mensaje inter-hub inválido",
            ));
        }
        let ok = bool_field(frame, "ok")?;
        if ok {
            if pending.protocol == 2 {
                strict_keys(
                    frame,
                    &[
                        "type", "request", "version", "ok", "proof", "roster", "project",
                    ],
                )?;
            } else {
                strict_keys(frame, &["type", "request", "ok", "proof", "roster"])?;
            }
        } else if version == Some(2) {
            strict_keys(frame, &["type", "request", "version", "ok"])?;
        } else {
            strict_keys(frame, &["type", "request", "ok"])?;
        }
        self.lock(&self.pending)?.remove(&request);
        if !ok {
            let retry_legacy = pending.protocol == 2 && version.is_none();
            if retry_legacy {
                let mut refusals = self.lock(&self.refusals)?;
                let count = refusals.entry(peer.identity.id.clone()).or_insert(0);
                *count = count.saturating_add(1);
            }
            return Ok(JoinResult::Refused {
                retry_legacy: retry_legacy
                    && self
                        .lock(&self.refusals)?
                        .get(&peer.identity.id)
                        .copied()
                        .unwrap_or(0)
                        >= 2,
            });
        }
        let roster = field(frame, "roster")?.clone();
        let proof = string_field(frame, "proof")?;
        let (legacy, project, expected) = if pending.protocol == 2 {
            if version != Some(2) {
                return Err(NetError::invalid(
                    "join_result_invalid",
                    "Versión de ingreso inválida",
                ));
            }
            let project = field(frame, "project")?.clone();
            let expected = join_proof_v2(
                &pending.key,
                "accept2",
                &pending.transcript,
                Some(&roster),
                Some(&project),
            )?;
            (false, Some(project), expected)
        } else {
            if version.is_some() {
                return Err(NetError::invalid(
                    "join_result_invalid",
                    "Versión de ingreso inválida",
                ));
            }
            let expected =
                join_proof_v1(&pending.key, "accept", &pending.transcript, Some(&roster))?;
            (true, None, expected)
        };
        if !same_proof(&expected, &proof) {
            return Err(NetError::new(
                403,
                "join_result_invalid",
                "Respuesta del hub creador inválida",
            ));
        }
        self.port
            .complete(JoinAccepted {
                peer: peer.identity.clone(),
                roster,
                project,
                legacy,
            })
            .await?;
        Ok(JoinResult::Accepted { legacy })
    }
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

fn bool_field(value: &JsValue, name: &str) -> Result<bool, NetError> {
    match field(value, name)? {
        JsValue::Bool(value) => Ok(*value),
        _ => Err(NetError::invalid(
            "join_invalid",
            format!("{name} inválido"),
        )),
    }
}

fn optional_number(value: &JsValue, name: &str) -> Result<Option<u8>, NetError> {
    match value.get(name) {
        None => Ok(None),
        Some(JsValue::Number(number)) if *number >= 0.0 && *number <= u8::MAX as f64 => {
            Ok(Some(*number as u8))
        }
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
    if uuid::Uuid::parse_str(value).is_ok() {
        Ok(())
    } else {
        Err(NetError::invalid("join_invalid", "request inválido"))
    }
}

fn validate_leader(leader: &JoinLeader) -> Result<(), NetError> {
    if (1..=200).contains(&leader.id.encode_utf16().count())
        && (1..=200).contains(&leader.label.encode_utf16().count())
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
