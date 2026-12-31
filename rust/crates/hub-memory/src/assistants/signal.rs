//! Something in a source that may need the owner, as the scan hands it to the inbox.

use hub_js::JsValue;

use crate::data::{Data, object};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Slack,
    Jira,
    Meeting,
    Pr,
    Contract,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Slack => "slack",
            Self::Jira => "jira",
            Self::Meeting => "meeting",
            Self::Pr => "pr",
            Self::Contract => "contract",
        }
    }
}

/// `evidence` keeps the property order of 1.0.3, which fingerprints and stored rows depend on.
#[derive(Clone, Debug, PartialEq)]
pub struct Signal {
    pub key: String,
    pub kind: Kind,
    pub title: String,
    pub text: String,
    pub at: String,
    pub url: String,
    pub score: f64,
    pub reasons: Vec<String>,
    pub fingerprint: String,
    pub source: Data,
    pub evidence: Option<Vec<JsValue>>,
}

pub(super) fn string(value: &str) -> JsValue {
    JsValue::String(value.into())
}

pub(super) fn strings<T: AsRef<str>>(values: &[T]) -> JsValue {
    JsValue::Array(values.iter().map(|v| string(v.as_ref())).collect())
}

impl Signal {
    pub fn to_js(&self) -> JsValue {
        let mut fields = object([
            ("key", string(&self.key)),
            ("kind", string(self.kind.name())),
            ("title", string(&self.title)),
            ("text", string(&self.text)),
            ("at", string(&self.at)),
            ("url", string(&self.url)),
            ("score", JsValue::Number(self.score)),
            ("reasons", strings(&self.reasons)),
            ("fingerprint", string(&self.fingerprint)),
            ("source", self.source.value().clone()),
        ]);
        if let (Some(evidence), JsValue::Object(entries)) = (&self.evidence, &mut fields) {
            entries.push(("evidence".into(), JsValue::Array(evidence.clone())));
        }
        fields
    }
}
