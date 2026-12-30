//! Types shared by the store of decisions, its adapters and whoever consumes them.

use std::fmt;

use hub_js::{JsValue, KeyOrder};
use sha2::{Digest, Sha256};

use crate::data::{js, object};
use crate::module::Reply;

#[derive(Debug)]
pub enum DecisionError {
    /// A rule of the decisions, told apart by its `code`.
    Rule {
        code: &'static str,
        message: &'static str,
    },
    Store(hub_store::Error),
    Memory(crate::error::Error),
}

impl DecisionError {
    pub fn rule(code: &'static str) -> Self {
        Self::Rule {
            code,
            message: code,
        }
    }

    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Rule { code, .. } => Some(code),
            _ => None,
        }
    }
}

impl fmt::Display for DecisionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rule { message, .. } => formatter.write_str(message),
            Self::Store(error) => error.fmt(formatter),
            Self::Memory(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for DecisionError {}

impl From<hub_store::Error> for DecisionError {
    fn from(error: hub_store::Error) -> Self {
        Self::Store(error)
    }
}

impl From<rusqlite::Error> for DecisionError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error.into())
    }
}

impl From<crate::error::Error> for DecisionError {
    fn from(error: crate::error::Error) -> Self {
        Self::Memory(error)
    }
}

pub type Result<T, E = DecisionError> = std::result::Result<T, E>;

/// JSON with its keys sorted: the same logical input gives the same bytes.
pub fn canonical_json(value: &JsValue) -> String {
    hub_js::canonical(value, KeyOrder::CodeUnits)
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

/// An item as the synthesis proposes it. `exact_effect` is what the executor applies without
/// interpretation; `operation_key` is the identity of the operation, by default the digest of the
/// effect. `ordinal` is given for every item of a request or for none.
#[derive(Clone, Debug)]
pub struct DecisionItemInput {
    pub ordinal: Option<f64>,
    pub kind: String,
    pub project_id: String,
    pub summary: String,
    pub exact_effect: JsValue,
    pub operation_key: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DecisionRequestInput {
    pub run_id: String,
    pub artifact_id: String,
    pub owner_id: String,
    pub project_ids: Vec<String>,
    pub items: Vec<DecisionItemInput>,
    pub expires_at: String,
}

#[derive(Clone, Debug)]
pub struct PublicDecisionItem {
    pub ordinal: i64,
    pub kind: String,
    pub summary: String,
    pub state: String,
    pub effect_digest: String,
}

#[derive(Clone, Debug)]
pub struct PublicDecisionRequest {
    pub request_id: String,
    pub run_id: String,
    pub revision: i64,
    pub state: String,
    pub expires_at: String,
    pub canonical_digest: String,
    pub items: Vec<PublicDecisionItem>,
}

impl PublicDecisionRequest {
    pub fn to_js(&self) -> JsValue {
        let items = self.items.iter().map(|item| {
            object([
                ("ordinal", js(item.ordinal)),
                ("kind", js(item.kind.as_str())),
                ("summary", js(item.summary.as_str())),
                ("state", js(item.state.as_str())),
                ("effect_digest", js(item.effect_digest.as_str())),
            ])
        });
        object([
            ("request_id", js(self.request_id.as_str())),
            ("run_id", js(self.run_id.as_str())),
            ("revision", js(self.revision)),
            ("state", js(self.state.as_str())),
            ("expires_at", js(self.expires_at.as_str())),
            ("canonical_digest", js(self.canonical_digest.as_str())),
            ("items", JsValue::Array(items.collect())),
        ])
    }
}

/// A non secret record that keeps control messages from being ingested, also after restoring a
/// copy without `decisions.sqlite`.
#[derive(Clone, Debug)]
pub struct Exclusion {
    pub integration: String,
    pub account: String,
    /// `message`, `thread`, `rfc_message_id` or `conversation`.
    pub kind: &'static str,
    pub native_id: String,
}

pub trait ExclusionSink: Send + Sync {
    fn add(&self, entries: Vec<Exclusion>) -> Reply<'_, (), DecisionError>;
}

/// The public state of one item, without codes or authority.
#[derive(Clone, Debug)]
pub struct PublicState {
    pub run_id: String,
    pub ordinal: i64,
    pub kind: String,
    pub effect_digest: String,
    pub state: &'static str,
}

impl PublicState {
    pub fn to_js(&self) -> JsValue {
        object([
            ("run_id", js(self.run_id.as_str())),
            ("ordinal", js(self.ordinal)),
            ("kind", js(self.kind.as_str())),
            ("effect_digest", js(self.effect_digest.as_str())),
            ("state", js(self.state)),
        ])
    }
}

/// Mirror of the state per item outside the store. A failure keeps the item pending.
pub trait PublicStateSink: Send + Sync {
    fn set(&self, entry: PublicState) -> Reply<'_, (), DecisionError>;
}

#[derive(Clone, Debug)]
pub struct FollowUpText {
    pub ordinal: i64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub enum Selection {
    All,
    Items(Vec<i64>),
}

impl Selection {
    fn to_js(&self) -> JsValue {
        match self {
            Self::All => js("all"),
            Self::Items(items) => numbers(items),
        }
    }
}

pub(super) fn numbers(items: &[i64]) -> JsValue {
    JsValue::Array(items.iter().map(|&item| js(item)).collect())
}

#[derive(Clone, Debug)]
pub enum ParsedReply {
    Approve {
        code: String,
        items: Selection,
        follow_ups: Vec<FollowUpText>,
    },
    Reject {
        code: Option<String>,
        items: Selection,
    },
    Revise {
        code: String,
        ordinal: i64,
        value: String,
    },
    Unrecognized(&'static str),
}

impl ParsedReply {
    pub fn to_js(&self) -> JsValue {
        match self {
            Self::Approve {
                code,
                items,
                follow_ups,
            } => {
                let mut entries = vec![
                    ("kind".into(), js("approve")),
                    ("code".into(), js(code.as_str())),
                    ("items".into(), items.to_js()),
                ];
                if !follow_ups.is_empty() {
                    let follow_ups = follow_ups.iter().map(|follow| {
                        object([
                            ("ordinal", js(follow.ordinal)),
                            ("text", js(follow.text.as_str())),
                        ])
                    });
                    entries.push(("follow_ups".into(), JsValue::Array(follow_ups.collect())));
                }
                JsValue::Object(entries)
            }
            Self::Reject { code, items } => object([
                ("kind", js("reject")),
                ("code", code.as_deref().map_or(JsValue::Null, js)),
                ("items", items.to_js()),
            ]),
            Self::Revise {
                code,
                ordinal,
                value,
            } => object([
                ("kind", js("revise")),
                ("code", js(code.as_str())),
                ("ordinal", js(*ordinal)),
                ("value", js(value.as_str())),
            ]),
            Self::Unrecognized(reason) => {
                object([("kind", js("unrecognized")), ("reason", js(*reason))])
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Approved {
    pub item_id: String,
    pub ordinal: i64,
    pub intent_id: String,
}

#[derive(Clone, Debug, Default)]
pub struct ConsumeResult {
    pub outcome: String,
    pub request_id: Option<String>,
    pub approved: Option<Vec<Approved>>,
    pub blocked_uncertain: Vec<i64>,
    pub rejected: Option<Vec<i64>>,
    pub revision: Option<(i64, String)>,
    pub follow_ups_recorded: i64,
    /// Projects with more than one follow up in the same reply: none of them is recorded.
    pub follow_ups_ambiguous: i64,
    /// Follow ups of a project that already had one for the request.
    pub follow_ups_ignored: i64,
}

impl ConsumeResult {
    pub fn to_js(&self) -> JsValue {
        let mut entries = vec![("outcome".into(), js(self.outcome.as_str()))];
        if let Some(request) = &self.request_id {
            entries.push(("request_id".into(), js(request.as_str())));
        }
        if let Some(approved) = &self.approved {
            let approved = approved.iter().map(|entry| {
                object([
                    ("item_id", js(entry.item_id.as_str())),
                    ("ordinal", js(entry.ordinal)),
                    ("intent_id", js(entry.intent_id.as_str())),
                ])
            });
            entries.push(("approved".into(), JsValue::Array(approved.collect())));
        }
        if !self.blocked_uncertain.is_empty() {
            entries.push(("blocked_uncertain".into(), numbers(&self.blocked_uncertain)));
        }
        if let Some(rejected) = &self.rejected {
            entries.push(("rejected".into(), numbers(rejected)));
        }
        if let Some((ordinal, value)) = &self.revision {
            let revision = object([("ordinal", js(*ordinal)), ("value", js(value.as_str()))]);
            entries.push(("revision".into(), revision));
        }
        for (key, count) in [
            ("follow_ups_recorded", self.follow_ups_recorded),
            ("follow_ups_ambiguous", self.follow_ups_ambiguous),
            ("follow_ups_ignored", self.follow_ups_ignored),
        ] {
            if count > 0 {
                entries.push((key.into(), js(count)));
            }
        }
        JsValue::Object(entries)
    }
}

/// What a delivery left: `sent`, `failed`, `uncertain` or `skipped`.
#[derive(Clone, Debug)]
pub struct DeliveryReceipt {
    pub state: &'static str,
    pub outbox_ref: Option<String>,
    pub error_code: Option<&'static str>,
}

impl DeliveryReceipt {
    pub fn to_js(&self) -> JsValue {
        let mut entries = vec![("state".into(), js(self.state))];
        if let Some(code) = self.error_code {
            entries.push(("error_code".into(), js(code)));
        }
        if let Some(outbox) = &self.outbox_ref {
            entries.push(("outbox_ref".into(), js(outbox.as_str())));
        }
        JsValue::Object(entries)
    }
}
