//! `packages/shared/src/assistants.ts`: settings, project profiles and the cases of the resident assistants.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::schema::{Schema, array, boolean, number, object, one_of, preprocess, string};
use crate::{js, timezone};

pub const ROLES: [&str; 3] = ["secretary", "pm", "developer"];

fn suffix_pattern() -> Option<&'static regress::Regex> {
    static PATTERN: LazyLock<Option<regress::Regex>> = LazyLock::new(|| {
        regress::Regex::with_flags(
            r"(?:^|-)([\da-f]{32}|[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12})$",
            "i",
        )
        .ok()
    });
    PATTERN.as_ref()
}

fn notion_host(host: &str) -> bool {
    static PATTERN: LazyLock<Option<regress::Regex>> =
        LazyLock::new(|| regress::Regex::new(r"^(?:[\w-]+\.)?notion\.(?:so|com|site)$").ok());
    PATTERN
        .as_ref()
        .is_some_and(|pattern| pattern.find(host).is_some())
}

/// The identifier in a Notion link or id, hyphenated and lowercase. Database links may carry a title slug.
pub fn notion_id(input: &str) -> Option<String> {
    let mut value = js::trim(input).to_owned();
    if value.contains("://") {
        let url = url::Url::parse(&value).ok()?;
        value = match url.scheme() {
            "collection" => url.host_str().unwrap_or_default().to_owned(),
            "https" if url.host_str().is_some_and(notion_host) => url
                .path_segments()
                .and_then(|segments| segments.rev().find(|part| !part.is_empty()))
                .unwrap_or_default()
                .to_owned(),
            _ => return None,
        };
    }
    let found = suffix_pattern()?.find(&value)?;
    let hex = value
        .get(found.group(1)?)?
        .replace('-', "")
        .to_ascii_lowercase();
    Some(
        [
            hex.get(0..8)?,
            hex.get(8..12)?,
            hex.get(12..16)?,
            hex.get(16..20)?,
            hex.get(20..)?,
        ]
        .join("-"),
    )
}

fn id() -> Schema {
    string().uuid()
}

fn notion_reference(value: &Value) -> Result<bool, &'static str> {
    Ok(value
        .as_str()
        .is_none_or(|text| text.is_empty() || notion_id(text).is_some()))
}

fn notion_ref() -> Schema {
    string()
        .trim()
        .max(1200)
        .refine_with(notion_reference, "Ingresá el enlace o ID de Notion")
        .default("")
}

fn has_database(settings: &Value) -> Result<bool, &'static str> {
    let areas = settings
        .get("areas")
        .and_then(Value::as_array)
        .is_some_and(|areas| !areas.is_empty());
    let database = settings
        .get("database")
        .and_then(Value::as_str)
        .is_some_and(|database| !database.is_empty());
    Ok(!areas || database)
}

fn notion_contracts() -> Schema {
    object(vec![
        ("database", notion_ref()),
        (
            "areas",
            array(string().trim().min(1).max(120))
                .max(12)
                .default(json!([])),
        ),
        ("area_property", string().trim().max(120).default("")),
    ])
    .strict()
    .refine_with(has_database, "Elegí la base de contratos de Notion")
}

fn contract_day() -> Schema {
    string().date().nullable()
}

fn project_contract() -> Schema {
    object(vec![
        ("id", id()),
        ("url", string()),
        ("title", string()),
        ("areas", array(string())),
        ("start", contract_day()),
        ("end", contract_day()),
        ("extension", contract_day()),
        ("closed", contract_day()),
    ])
}

pub static PROJECT_CONTRACTS: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("items", array(project_contract())),
        ("verified_at", string().datetime(false)),
        ("status", one_of(&["verified", "unavailable"])),
    ])
});

fn clock_time() -> Schema {
    string().regex(r"^(?:[01]\d|2[0-3]):[0-5]\d$")
}

fn known_zone(value: &Value) -> Result<bool, &'static str> {
    Ok(value.as_str().is_some_and(timezone::is_valid))
}

fn zone() -> Schema {
    string().max(100).refine(known_zone)
}

pub static ROLE: LazyLock<Schema> = LazyLock::new(|| one_of(&ROLES));

fn watch() -> Schema {
    let member = || string().regex("^[UW][A-Z0-9]{2,30}$");
    object(vec![
        ("connector_id", id()),
        ("channel", string().regex("^[CG][A-Z0-9]{2,30}$")),
        ("owner", member()),
        ("team", string().regex("^T[A-Z0-9]{2,30}$")),
        ("colleagues", array(member()).max(100).default(json!([]))),
    ])
    .strict()
}

pub static WATCH: LazyLock<Schema> = LazyLock::new(watch);

fn profile_fields() -> Schema {
    object(vec![
        ("active", boolean().default(false)),
        ("delay_minutes", number().int().min(1).max(240).default(10)),
        ("timezone", zone().default(timezone::system())),
        ("start", clock_time().default("09:00")),
        ("end", clock_time().default("18:00")),
        (
            "weekdays",
            array(number().int().min(0).max(6))
                .min(1)
                .max(7)
                .default(json!([1, 2, 3, 4, 5])),
        ),
        ("threshold", number().int().min(1).max(10).default(5)),
        ("night_work", boolean().default(true)),
        ("keep_awake", boolean().default(false)),
        ("slack", array(watch()).max(30).default(json!([]))),
        (
            "github_repos",
            array(string().regex(r"^[\w-]+\/[\w.-]+$"))
                .max(12)
                .default(json!([])),
        ),
        ("jira_owner", string().max(180).default("")),
        ("notion_project", notion_ref()),
        (
            "jira_assignee_scope",
            one_of(&["mine", "project"]).default("mine"),
        ),
        ("style", string().trim().max(2000).default("")),
        ("repository", string().max(2000).default("")),
        (
            "files",
            array(string().trim().min(1).max(300))
                .max(30)
                .default(json!([])),
        ),
        (
            "verify",
            array(string().min(1).max(400)).max(24).default(json!([])),
        ),
    ])
    .strict()
}

fn distinct_hours(settings: &Value) -> Result<bool, &'static str> {
    Ok(settings.get("start") != settings.get("end"))
}

const HOURS_MESSAGE: &str = "El horario debe tener un inicio y un fin distintos";

/// Older clients and backups can still send the retired daily limit.
fn without_daily_limit(mut input: Option<Value>) -> Option<Value> {
    if let Some(Value::Object(map)) = &mut input {
        map.shift_remove("daily_turns");
    }
    input
}

pub static PROFILE: LazyLock<Schema> = LazyLock::new(|| {
    preprocess(
        without_daily_limit,
        profile_fields().refine_with(distinct_hours, HOURS_MESSAGE),
    )
});

fn notice_settings() -> Schema {
    object(vec![
        ("pause_in_meetings", boolean().default(true)),
        ("adaptive_cooldown", boolean().default(true)),
        (
            "interrupt_severity",
            number().int().min(1).max(10).nullable().default(9),
        ),
        (
            "cooldown_minutes",
            number().int().min(1).max(180).default(15),
        ),
        (
            "reminder_minutes",
            number().int().min(5).max(240).default(30),
        ),
        ("daily_limit", number().int().min(1).max(4).default(3)),
    ])
    .strict()
}

pub static NOTICE_SETTINGS: LazyLock<Schema> = LazyLock::new(notice_settings);

pub static PORTFOLIO_POLICY: LazyLock<Schema> = LazyLock::new(|| {
    let fields = profile_fields()
        .pick(&[
            "delay_minutes",
            "threshold",
            "jira_assignee_scope",
            "timezone",
            "start",
            "end",
            "weekdays",
            "night_work",
            "keep_awake",
            "style",
        ])
        .extend(vec![
            ("notifications", notice_settings().prefault(json!({}))),
            ("notion_contracts", notion_contracts().prefault(json!({}))),
        ])
        .refine_with(distinct_hours, HOURS_MESSAGE);
    preprocess(without_daily_limit, fields)
});

pub static TEXT_INPUT: LazyLock<Schema> = LazyLock::new(|| string().trim().min(1).max(4000));

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Secretary,
    Pm,
    Developer,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NotionContractSettings {
    pub database: String,
    pub areas: Vec<String>,
    pub area_property: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectContract {
    pub id: String,
    pub url: String,
    pub title: String,
    pub areas: Vec<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub extension: Option<String>,
    pub closed: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectContracts {
    pub items: Vec<ProjectContract>,
    pub verified_at: String,
    pub status: String,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Watch {
    pub connector_id: String,
    pub channel: String,
    pub owner: String,
    pub team: String,
    pub colleagues: Vec<String>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JiraAssigneeScope {
    Mine,
    Project,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub active: bool,
    pub delay_minutes: u32,
    pub timezone: String,
    pub start: String,
    pub end: String,
    pub weekdays: Vec<u8>,
    pub threshold: u8,
    pub night_work: bool,
    pub keep_awake: bool,
    pub slack: Vec<Watch>,
    pub github_repos: Vec<String>,
    pub jira_owner: String,
    pub notion_project: String,
    pub jira_assignee_scope: JiraAssigneeScope,
    pub style: String,
    pub repository: String,
    pub files: Vec<String>,
    pub verify: Vec<String>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NoticeSettings {
    pub pause_in_meetings: bool,
    pub adaptive_cooldown: bool,
    pub interrupt_severity: Option<u8>,
    pub cooldown_minutes: u32,
    pub reminder_minutes: u32,
    pub daily_limit: u8,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortfolioPolicy {
    pub delay_minutes: u32,
    pub threshold: u8,
    pub jira_assignee_scope: JiraAssigneeScope,
    pub timezone: String,
    pub start: String,
    pub end: String,
    pub weekdays: Vec<u8>,
    pub night_work: bool,
    pub keep_awake: bool,
    pub style: String,
    pub notifications: NoticeSettings,
    pub notion_contracts: NotionContractSettings,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub id: String,
    pub title: String,
    pub text: String,
    pub url: String,
    pub at: String,
    pub remote: bool,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignalKind {
    Slack,
    Jira,
    Meeting,
    Pr,
    Contract,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Signal {
    pub key: String,
    pub kind: SignalKind,
    pub title: String,
    pub text: String,
    pub at: String,
    pub url: String,
    #[serde(serialize_with = "js::serialize")]
    pub score: f64,
    pub reasons: Vec<String>,
    pub fingerprint: String,
    pub source: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Vec<Evidence>>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseState {
    Open,
    Handled,
    Sent,
    Sending,
    Uncertain,
    Closed,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseRow {
    pub id: String,
    pub project_id: String,
    pub source_key: String,
    pub kind: SignalKind,
    pub title: String,
    #[serde(serialize_with = "js::serialize")]
    pub score: f64,
    pub reason: String,
    pub state: CaseState,
    #[cfg_attr(feature = "ts", ts(type = "Record<string, unknown>"))]
    pub source: Map<String, Value>,
    pub evidence: Vec<Evidence>,
    pub fingerprint: String,
    pub draft: Option<String>,
    pub revision: i64,
    pub send_id: Option<String>,
    pub receipt: Option<String>,
    pub updated_at: String,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoticeKind {
    Slack,
    Jira,
    Meeting,
    Pr,
    Contract,
    Work,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NoticeEntry {
    pub id: String,
    pub project_id: String,
    pub project: String,
    pub revision: i64,
    pub kind: NoticeKind,
    pub source: String,
    pub title: String,
    pub reason: String,
    pub suggestion: String,
    pub url: String,
    pub route: String,
    pub severity: i64,
    pub priority: i64,
    pub calendar: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssistantNotice {
    pub id: String,
    pub revision: i64,
    pub delivery_id: String,
    pub route: String,
    pub title: String,
    pub body: String,
    pub pending_count: i64,
    pub entries: Vec<NoticeEntry>,
}
