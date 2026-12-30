use hmac::{Hmac, Mac};
use hub_contracts::Secret;
use hub_js::{JsValue, KeyOrder, canonical};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::NetError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinTranscript {
    pub request: String,
    pub nonce: String,
    pub joiner: String,
    pub creator: String,
    pub joiner_noise: String,
    pub creator_noise: String,
}

impl JoinTranscript {
    fn value(&self) -> JsValue {
        JsValue::Object(vec![
            (
                "request".into(),
                JsValue::String(self.request.as_str().into()),
            ),
            ("nonce".into(), JsValue::String(self.nonce.as_str().into())),
            (
                "joiner".into(),
                JsValue::String(self.joiner.as_str().into()),
            ),
            (
                "creator".into(),
                JsValue::String(self.creator.as_str().into()),
            ),
            (
                "joiner_noise".into(),
                JsValue::String(self.joiner_noise.as_str().into()),
            ),
            (
                "creator_noise".into(),
                JsValue::String(self.creator_noise.as_str().into()),
            ),
        ])
    }
}

fn digest(value: &JsValue) -> String {
    hex::encode(Sha256::digest(
        canonical(value, KeyOrder::CodeUnits).as_bytes(),
    ))
}

fn object(entries: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn string(value: String) -> JsValue {
    JsValue::String(value.as_str().into())
}

fn hmac(key: &Secret, value: &JsValue) -> Result<String, NetError> {
    let key = Zeroizing::new(
        hex::decode(key.expose())
            .map_err(|_| NetError::invalid("join_proof_invalid", "clave de prueba inválida"))?,
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_slice())
        .map_err(|_| NetError::invalid("join_proof_invalid", "clave de prueba inválida"))?;
    mac.update(canonical(value, KeyOrder::CodeUnits).as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

pub fn rendezvous_topic(code: &Secret) -> String {
    digest(&object(vec![
        (
            "protocol",
            JsValue::String("agenthub-interhub-join-v1".into()),
        ),
        ("code", JsValue::String(code.expose().into())),
    ]))
}

pub fn channel_topic(channel_id: &str) -> String {
    digest(&object(vec![
        ("protocol", JsValue::String("agenthub-interhub-v1".into())),
        ("channel", JsValue::String(channel_id.into())),
    ]))
}

pub fn code_key(code: &Secret) -> Secret {
    Secret::new(digest(&object(vec![
        (
            "protocol",
            JsValue::String("agenthub-interhub-proof-v1".into()),
        ),
        ("code", JsValue::String(code.expose().into())),
    ])))
}

pub fn join_proof_v1(
    key: &Secret,
    purpose: &str,
    transcript: &JoinTranscript,
    roster: Option<&JsValue>,
) -> Result<String, NetError> {
    let roster = roster.map_or(JsValue::Null, |value| string(digest(value)));
    hmac(
        key,
        &object(vec![
            ("purpose", JsValue::String(purpose.into())),
            ("transcript", transcript.value()),
            ("roster", roster),
        ]),
    )
}

pub fn join_proof_v2(
    key: &Secret,
    purpose: &str,
    transcript: &JoinTranscript,
    roster: Option<&JsValue>,
    project: Option<&JsValue>,
) -> Result<String, NetError> {
    let mut entries = vec![
        ("purpose", JsValue::String(purpose.into())),
        ("transcript", transcript.value()),
    ];
    if purpose == "accept2" {
        entries.push((
            "roster",
            roster.map_or(JsValue::Null, |value| string(digest(value))),
        ));
        let null = JsValue::Null;
        entries.push(("project", string(digest(project.unwrap_or(&null)))));
    }
    hmac(key, &object(entries))
}

pub fn same_proof(expected: &str, actual: &str) -> bool {
    let (Ok(expected), Ok(actual)) = (hex::decode(expected), hex::decode(actual)) else {
        return false;
    };
    if expected.len() != actual.len() {
        return false;
    }
    expected
        .iter()
        .zip(actual.iter())
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}
