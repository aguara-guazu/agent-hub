//! `packages/memory/src/contracts.ts`: inputs of the memory service.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::ContractError;
use crate::js;
use crate::schema::{
    Schema, array, boolean, coerced_number, json as any_json, number, object, one_of, record,
    string,
};

pub const KINDS: [&str; 11] = [
    "company",
    "project",
    "person",
    "meeting",
    "event",
    "document",
    "message",
    "issue",
    "note",
    "collection",
    "fact",
];
const PROVIDERS: [&str; 5] = ["manual", "google", "notion", "slack", "jira"];
const CONNECTOR_PROVIDERS: [&str; 4] = ["google", "notion", "slack", "jira"];
const SOURCE_KINDS: [&str; 6] = ["meeting", "event", "document", "message", "issue", "note"];
const FIELD_TYPES: [&str; 7] = [
    "text", "number", "boolean", "date", "datetime", "entity", "json",
];
const KEY_PATTERN: &str = "^[a-z][a-z0-9_]{0,63}$";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntityKind {
    Company,
    Project,
    Person,
    Meeting,
    Event,
    Document,
    Message,
    Issue,
    Note,
    Collection,
    Fact,
}

pub fn id() -> Schema {
    string().uuid()
}

pub fn instant() -> Schema {
    string().datetime(true)
}

fn json_object() -> Schema {
    record(any_json())
}

fn ids(max: u32) -> Schema {
    array(id()).max(max)
}

fn title() -> Schema {
    string().trim().min(1).max(500)
}

fn name() -> Schema {
    string().trim().min(1).max(200)
}

pub static ID: LazyLock<Schema> = LazyLock::new(id);
pub static KIND: LazyLock<Schema> = LazyLock::new(|| one_of(&KINDS));
pub static INSTANT: LazyLock<Schema> = LazyLock::new(instant);
pub static JSON_OBJECT: LazyLock<Schema> = LazyLock::new(json_object);

fn distinct_keys(fields: &Value) -> Result<bool, &'static str> {
    let Some(fields) = fields.as_array() else {
        return Ok(true);
    };
    let keys: std::collections::HashSet<String> = fields
        .iter()
        .map(|field| field.get("key").map_or_else(String::new, Value::to_string))
        .collect();
    Ok(keys.len() == fields.len())
}

pub static FIELDS: LazyLock<Schema> = LazyLock::new(|| {
    array(
        object(vec![
            ("key", string().regex(KEY_PATTERN)),
            ("label", string().trim().min(1).max(100)),
            ("type", one_of(&FIELD_TYPES)),
            ("required", boolean().default(false)),
        ])
        .strict(),
    )
    .max(64)
    .refine_with(distinct_keys, "Campos repetidos")
});

pub static ENTITY_INPUT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("kind", one_of(&KINDS)),
        ("allow_duplicate", boolean().default(false)),
        (
            "assigned_project_override",
            string().trim().min(10).max(500).optional(),
        ),
        ("title", title()),
        ("data", json_object().default(json!({}))),
        ("project_ids", ids(100).default(json!([]))),
    ])
    .strict()
});

pub static ENTITY_PATCH: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("allow_duplicate", boolean().optional()),
        ("title", title().optional()),
        ("data", json_object().optional()),
        ("expected_updated_at", instant().optional()),
    ])
    .strict()
});

fn distinct_ends(link: &Value) -> Result<bool, &'static str> {
    Ok(link.get("from_id") != link.get("to_id"))
}

pub static LINK_INPUT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("from_id", id()),
        ("to_id", id()),
        ("type", string().regex(KEY_PATTERN)),
        ("data", json_object().default(json!({}))),
        ("evidence_ids", ids(100).default(json!([]))),
    ])
    .strict()
    .refine_with(
        distinct_ends,
        "Una relación requiere dos entidades distintas",
    )
});

fn participant() -> Schema {
    object(vec![
        ("external_id", string().min(1).max(512)),
        ("name", string().max(300)),
        ("email", string().email().optional()),
        ("person_id", id().optional()),
        ("identity_verified", boolean().default(false)),
        (
            "email_status",
            one_of(&["verified", "missing", "ambiguous", "permission_required"]).optional(),
        ),
        ("email_source", string().max(1000).optional()),
        (
            "email_candidates",
            array(string().email()).max(30).optional(),
        ),
    ])
    .strict()
}

fn fragment() -> Schema {
    object(vec![
        ("text", string().min(1).max(100_000)),
        ("external_id", string().max(512).optional()),
        ("speaker", string().max(512).optional()),
        ("start_time", instant().optional()),
        ("end_time", instant().optional()),
        ("offset_ms", number().int().min(0).optional()),
        ("project_ids", ids(100).optional()),
        ("metadata", json_object().default(json!({}))),
    ])
    .strict()
}

pub static PARTICIPANT_INPUT: LazyLock<Schema> = LazyLock::new(participant);
pub static FRAGMENT_INPUT: LazyLock<Schema> = LazyLock::new(fragment);

fn http_url(value: &Value) -> Result<bool, &'static str> {
    let parsed = js::url(value.as_str().unwrap_or_default()).ok_or("Invalid URL")?;
    Ok(matches!(parsed.url.scheme(), "http" | "https"))
}

pub static IMPORT_INPUT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("provider", one_of(&PROVIDERS).default("manual")),
        ("account", string().min(1).max(512).default("local")),
        ("external_id", string().min(1).max(1024)),
        ("kind", one_of(&SOURCE_KINDS)),
        ("title", title()),
        (
            "url",
            string()
                .url()
                .refine_with(http_url, "URL HTTP requerida")
                .optional(),
        ),
        ("occurred_at", instant().optional()),
        ("timezone", string().max(100).optional()),
        ("text", string().max(5_000_000).default("")),
        (
            "participants",
            array(participant()).max(1000).default(json!([])),
        ),
        (
            "fragments",
            array(fragment()).max(20_000).default(json!([])),
        ),
        ("project_ids", ids(100).default(json!([]))),
        ("metadata", json_object().default(json!({}))),
        ("original", any_json().optional()),
        ("connector_id", id().optional()),
    ])
    .strict()
});

pub static SEARCH_INPUT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("query", string().trim().max(2000).default("")),
        ("project_id", id().optional()),
        ("person_id", id().optional()),
        ("unassigned", boolean().default(false)),
        ("kind", one_of(&KINDS).optional()),
        ("provider", string().max(30).optional()),
        ("from", instant().optional()),
        ("to", instant().optional()),
        (
            "mode",
            one_of(&["hybrid", "text", "semantic"]).default("hybrid"),
        ),
        ("limit", coerced_number().int().min(1).max(100).default(30)),
        (
            "offset",
            coerced_number().int().min(0).max(1_000_000).default(0),
        ),
    ])
    .strict()
});

pub static RECORD_INPUT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("values", json_object()),
        ("evidence_ids", ids(100).default(json!([]))),
        ("idempotency_key", string().min(1).max(512).optional()),
    ])
    .strict()
});

pub static RULE_INPUT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("collection_id", id()),
        ("name", name()),
        ("instructions", string().trim().min(1).max(8000)),
        ("project_ids", ids(100).default(json!([]))),
        ("person_id", id().optional()),
        ("enabled", boolean().default(true)),
    ])
    .strict()
});

pub static CONNECTOR_INPUT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("provider", one_of(&CONNECTOR_PROVIDERS)),
        ("name", name()),
        ("config", json_object().default(json!({}))),
        ("project_ids", ids(100).default(json!([]))),
        ("enabled", boolean().default(false)),
        (
            "interval_minutes",
            number().int().min(5).max(1440).default(30),
        ),
    ])
    .strict()
});

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionField {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub field_type: String,
    pub required: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EntityInput {
    pub kind: EntityKind,
    pub allow_duplicate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned_project_override: Option<String>,
    pub title: String,
    pub data: Map<String, Value>,
    pub project_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EntityPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_duplicate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_updated_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkInput {
    pub from_id: String,
    pub to_id: String,
    #[serde(rename = "type")]
    pub link_type: String,
    pub data: Map<String, Value>,
    pub evidence_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParticipantInput {
    pub external_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person_id: Option<String>,
    pub identity_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_candidates: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FragmentInput {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_ids: Option<Vec<String>>,
    pub metadata: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImportInput {
    pub provider: String,
    pub account: String,
    pub external_id: String,
    pub kind: EntityKind,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub text: String,
    pub participants: Vec<ParticipantInput>,
    pub fragments: Vec<FragmentInput>,
    pub project_ids: Vec<String>,
    pub metadata: Map<String, Value>,
    /// `Some(Value::Null)` is an explicit `null`, distinct from an absent field.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "js::present"
    )]
    pub original: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connector_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchInput {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person_id: Option<String>,
    pub unassigned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<EntityKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub mode: String,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordInput {
    pub values: Map<String, Value>,
    pub evidence_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RuleInput {
    pub collection_id: String,
    pub name: String,
    pub instructions: String,
    pub project_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person_id: Option<String>,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectorInput {
    pub provider: String,
    pub name: String,
    pub config: Map<String, Value>,
    pub project_ids: Vec<String>,
    pub enabled: bool,
    pub interval_minutes: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    pub id: String,
    pub kind: EntityKind,
    pub title: String,
    pub data: Map<String, Value>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fragment {
    pub id: String,
    pub version_id: String,
    pub ordinal: i64,
    pub text: String,
    pub speaker_id: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub offset_ms: Option<i64>,
    pub metadata: Map<String, Value>,
}

/// An absolute local path received from an agent or the UI. On Windows the Git Bash (`/c/...`) and WSL (`/mnt/c/...`)
/// spellings become `C:\...`, and anything else needs a drive letter or a UNC prefix.
pub fn local_path(path: &str, message: &str, windows: bool) -> Result<String, ContractError> {
    let rejected = || ContractError::new(422, message);
    if !windows {
        return if path.starts_with('/') {
            Ok(path.to_owned())
        } else {
            Err(rejected())
        };
    }
    let native = drive_from_posix(path).unwrap_or_else(|| path.to_owned());
    let mut chars = native.chars();
    let drive = matches!((chars.next(), chars.next(), chars.next()), (Some(letter), Some(':'), Some('\\' | '/')) if letter.is_ascii_alphabetic());
    let separator = |c: char| c == '\\' || c == '/';
    let unc = native
        .strip_prefix(separator)
        .and_then(|rest| rest.strip_prefix(separator))
        .is_some_and(|rest| {
            rest.split_once(separator).is_some_and(|(server, share)| {
                !server.is_empty() && share.chars().next().is_some_and(|c| !separator(c))
            })
        });
    if drive || unc {
        Ok(native)
    } else {
        Err(rejected())
    }
}

fn drive_from_posix(path: &str) -> Option<String> {
    let rest = path
        .strip_prefix("/mnt")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(path)
        .strip_prefix('/')?;
    let mut chars = rest.chars();
    let letter = chars.next().filter(char::is_ascii_alphabetic)?;
    let tail = match chars.next() {
        None => "",
        Some('/') => chars.as_str(),
        Some(_) => return None,
    };
    Some(format!(
        "{}:\\{}",
        letter.to_ascii_uppercase(),
        tail.replace('/', "\\")
    ))
}

/// Member of `\s` in a JavaScript pattern.
pub fn is_space(c: char) -> bool {
    js::is_space(c)
}

/// Text input trimmed the way `String.prototype.trim` does.
pub fn trimmed(text: &str) -> &str {
    js::trim(text)
}
