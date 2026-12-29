//! `usage-consumption.ts` and `usage-quota.ts`: token and credit accounting of the agent CLIs and their quota pools.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::text_enum;
use crate::js;
use crate::schema::{Schema, array, boolean, number, object, one_of, partial_record, string};

pub const CONSUMPTION_CLIS: [&str; 3] = ["claude_code", "codex_cli", "kiro"];
pub const CONSUMPTION_ORIGINS: [&str; 8] = [
    "model",
    "person",
    "cli_tools",
    "mcp_tools",
    "hub_tools",
    "fixed",
    "compaction",
    "unknown",
];
pub const LINK_SOURCES: [&str; 3] = ["hook", "fleet_runtime", "kiro_env"];
const UNITS: [&str; 2] = ["tokens", "credits"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConsumptionEvent {
    pub dedupe_key: String,
    pub hub_session_id: String,
    pub native_session_id: String,
    pub cli_kind: String,
    pub model: Option<String>,
    pub occurred_at: String,
    /// Kiro reports credits; Claude Code and Codex report tokens.
    pub unit: String,
    /// Excludes cache reads and writes, in every unit.
    #[serde(serialize_with = "js::serialize")]
    pub input: f64,
    #[serde(serialize_with = "js::serialize")]
    pub output: f64,
    #[serde(serialize_with = "js::serialize")]
    pub cache_write: f64,
    /// Part of `cache_write` billed with the 1 h retention rate.
    #[serde(serialize_with = "js::serialize")]
    pub cache_write_1h: f64,
    #[serde(serialize_with = "js::serialize")]
    pub cache_read: f64,
    #[serde(serialize_with = "js::serialize")]
    pub credits: f64,
    #[serde(serialize_with = "js::serialize_option")]
    pub context_tokens: Option<f64>,
    #[serde(serialize_with = "js::serialize_option")]
    pub context_window: Option<f64>,
    #[serde(serialize_with = "js::serialize_option")]
    pub context_pct: Option<f64>,
    pub compaction: bool,
    #[serde(serialize_with = "js::serialize")]
    pub model_calls: f64,
    /// Amount per origin, in the event's unit.
    pub breakdown: Map<String, Value>,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkCursor {
    pub hub_session_id: String,
    pub native_session_id: String,
    pub cli_kind: String,
    pub source: String,
    pub file_path: Option<String>,
    pub file_offset: i64,
    pub scan_state: Value,
}

fn amount() -> Schema {
    number().min(0)
}

pub static CONSUMPTION_EVENT: LazyLock<Schema> = LazyLock::new(|| {
    let key = || string().min(1).max(200);
    object(vec![
        ("dedupe_key", string().min(1).max(300)),
        ("hub_session_id", key()),
        ("native_session_id", key()),
        ("cli_kind", one_of(&CONSUMPTION_CLIS)),
        ("model", string().max(200).nullable()),
        ("occurred_at", string().datetime(false)),
        ("unit", one_of(&UNITS)),
        ("input", amount()),
        ("output", amount()),
        ("cache_write", amount()),
        ("cache_write_1h", amount()),
        ("cache_read", amount()),
        ("credits", amount()),
        ("context_tokens", amount().nullable()),
        ("context_window", amount().nullable()),
        ("context_pct", amount().nullable()),
        ("compaction", boolean()),
        ("model_calls", number().int().min(0)),
        ("breakdown", partial_record(&CONSUMPTION_ORIGINS, amount())),
        ("source", one_of(&["file", "acp"])),
    ])
    .strict()
});

/// Origin of a tool result. Claude Code names Hub tools `mcp__hub__*`, Codex `mcp__hub.*`.
pub fn classify_tool(name: &str, server: Option<&str>) -> &'static str {
    let server = server.filter(|server| !server.is_empty());
    if server == Some("hub") || name.starts_with("mcp__hub__") || name.starts_with("mcp__hub.") {
        return "hub_tools";
    }
    if server.is_some() || name.starts_with("mcp__") {
        "mcp_tools"
    } else {
        "cli_tools"
    }
}

fn category() -> Schema {
    object(vec![("chars", amount().optional())])
        .loose()
        .optional()
}

fn chars(fields: &[&'static str]) -> Schema {
    object(
        fields
            .iter()
            .map(|field| (*field, amount().optional()))
            .collect(),
    )
    .loose()
    .optional()
}

const FIXED_CATEGORIES: [&str; 10] = [
    "kiroInstructions",
    "toolSpecs",
    "mcpTools",
    "agentsIndex",
    "skillsIndex",
    "powersIndex",
    "steering",
    "skills",
    "workspace",
    "memory",
];

static TURN_COMPLETION: LazyLock<Schema> = LazyLock::new(|| {
    let summary = object(vec![
        ("usage", amount().optional()),
        ("unit", string().optional()),
        ("unitPlural", string().optional()),
        ("usedTools", array(string()).optional()),
    ])
    .loose();
    let mut categories: Vec<(&'static str, Schema)> = [
        "kiroInstructions",
        "toolSpecs",
        "mcpTools",
        "agentsIndex",
        "skillsIndex",
        "powersIndex",
        "steering",
        "skills",
        "attachedFiles",
        "other",
        "workspace",
        "memory",
    ]
    .into_iter()
    .map(|name| (name, category()))
    .collect();
    categories.push(("toolIO", chars(&["inputChars", "outputChars"])));
    categories.push((
        "history",
        chars(&[
            "userChars",
            "assistantChars",
            "thinkingChars",
            "compactionSummaryChars",
        ]),
    ));
    let breakdown = object(vec![
        ("modelCalls", amount().optional()),
        (
            "window",
            object(vec![
                ("usagePercentage", amount().optional()),
                ("sizeTokens", amount()),
            ])
            .loose(),
        ),
        ("compacted", boolean().optional()),
        ("categories", object(categories).loose()),
    ])
    .loose();
    object(vec![
        ("promptTurnSummaries", array(summary)),
        ("requestIds", array(string()).optional()),
        ("turnId", string().min(1).optional()),
        ("executionId", string().min(1).optional()),
        ("contextBreakdown", breakdown.optional()),
    ])
    .loose()
});

static CONTEXT_USAGE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("usagePercentage", amount().optional()),
        (
            "contextUsage",
            object(vec![("usagePercentage", amount())])
                .loose()
                .optional(),
        ),
    ])
    .loose()
});

static SESSION_UPDATE: LazyLock<Schema> = LazyLock::new(|| {
    let kiro = object(vec![("kind", string().optional())])
        .loose()
        .optional();
    object(vec![
        ("sessionUpdate", string()),
        ("_meta", object(vec![("kiro", kiro)]).loose().optional()),
    ])
    .loose()
});

#[derive(Debug)]
pub struct KiroSessionContext<'a> {
    pub hub_session_id: &'a str,
    pub native_session_id: &'a str,
    pub seq: i64,
    pub at: &'a str,
    pub last_context_pct: Option<f64>,
}

#[derive(Debug, Default, PartialEq)]
pub struct KiroSessionInfo {
    pub event: Option<ConsumptionEvent>,
    pub context_pct: Option<f64>,
}

fn field<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |current, key| current.get(key))
}

fn measure(value: &Value, path: &[&str]) -> Option<f64> {
    match field(value, path) {
        Some(Value::Number(n)) => Some(js::number_value(n)),
        _ => None,
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Usage that Kiro's ACP server reports in `session_info_update`. The default result means the update carries no
/// usage; `None` means a usage update does not have the expected shape, so the session shows no data.
pub fn parse_kiro_session_info(
    update: &Value,
    context: &KiroSessionContext<'_>,
) -> Option<KiroSessionInfo> {
    let head = SESSION_UPDATE.parse(Some(update)).ok()?;
    if text(&head, "sessionUpdate") != Some("session_info_update") {
        return Some(KiroSessionInfo::default());
    }
    let Some(meta) = field(update, &["_meta", "kiro"]) else {
        return Some(KiroSessionInfo::default());
    };
    let kind = text(meta, "kind");
    if kind == Some("context_usage") {
        let usage = CONTEXT_USAGE.parse(Some(meta)).ok()?;
        let pct = measure(&usage, &["contextUsage", "usagePercentage"])
            .or_else(|| measure(&usage, &["usagePercentage"]))?;
        return Some(KiroSessionInfo {
            event: None,
            context_pct: Some(pct),
        });
    }
    let completion = kind == Some("turn_completion")
        || (kind.is_none() && meta.get("promptTurnSummaries").is_some_and(Value::is_array));
    if !completion {
        return Some(KiroSessionInfo::default());
    }
    let parsed = TURN_COMPLETION.parse(Some(meta)).ok()?;
    turn_event(&parsed, context)
}

fn turn_event(parsed: &Value, context: &KiroSessionContext<'_>) -> Option<KiroSessionInfo> {
    let summaries = parsed.get("promptTurnSummaries")?.as_array()?;
    let metered: Vec<&Value> = summaries
        .iter()
        .filter(|item| item.get("usage").is_some())
        .collect();
    if metered.is_empty() {
        return Some(KiroSessionInfo::default());
    }
    let credit_items: Vec<&Value> = metered
        .into_iter()
        .filter(|item| {
            text(item, "unit") == Some("credit") || text(item, "unitPlural") == Some("credits")
        })
        .collect();
    if credit_items.is_empty() {
        return None;
    }
    let credits = credit_items.iter().fold(0.0, |sum, item| {
        sum + measure(item, &["usage"]).unwrap_or(0.0)
    });

    let breakdown_source = parsed.get("contextBreakdown");
    let pct = breakdown_source
        .and_then(|b| measure(b, &["window", "usagePercentage"]))
        .or(context.last_context_pct);
    let mut breakdown = Map::new();
    if let Some(categories) = breakdown_source.and_then(|b| b.get("categories")) {
        for (origin, weight, total) in weights(categories, &credit_items) {
            if weight > 0.0 {
                breakdown.insert(origin.to_owned(), js::number(credits * weight / total));
            }
        }
    }
    // Without a context breakdown the credits stay in the total under the unknown origin.
    if breakdown.is_empty() && credits > 0.0 {
        breakdown.insert("unknown".to_owned(), js::number(credits));
    }

    let request_ids: Vec<&str> = parsed
        .get("requestIds")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let turn = if request_ids.is_empty() {
        text(parsed, "turnId")
            .or_else(|| text(parsed, "executionId"))
            .map_or_else(|| context.seq.to_string(), str::to_owned)
    } else {
        request_ids.join(",")
    };
    let key: Vec<u16> = format!("kr:{}:{turn}", context.native_session_id)
        .encode_utf16()
        .take(300)
        .collect();

    let event = ConsumptionEvent {
        dedupe_key: String::from_utf16_lossy(&key),
        hub_session_id: context.hub_session_id.to_owned(),
        native_session_id: context.native_session_id.to_owned(),
        cli_kind: "kiro".to_owned(),
        model: None,
        occurred_at: context.at.to_owned(),
        unit: "credits".to_owned(),
        input: 0.0,
        output: 0.0,
        cache_write: 0.0,
        cache_write_1h: 0.0,
        cache_read: 0.0,
        credits,
        context_tokens: None,
        context_window: breakdown_source.and_then(|b| measure(b, &["window", "sizeTokens"])),
        context_pct: pct,
        compaction: breakdown_source.and_then(|b| b.get("compacted")) == Some(&Value::Bool(true)),
        model_calls: breakdown_source
            .and_then(|b| measure(b, &["modelCalls"]))
            .unwrap_or(1.0),
        breakdown,
        source: "acp".to_owned(),
    };
    Some(KiroSessionInfo {
        event: Some(event),
        context_pct: pct,
    })
}

/// `(origin, weight, total)` in the order 1.0.1 inserts them; the sums depend on it to the last bit.
fn weights(categories: &Value, credit_items: &[&Value]) -> Vec<(&'static str, f64, f64)> {
    let chars = |name: &str| measure(categories, &[name, "chars"]).unwrap_or(0.0);
    let history = |name: &str| measure(categories, &["history", name]).unwrap_or(0.0);
    let tool_io = measure(categories, &["toolIO", "inputChars"]).unwrap_or(0.0)
        + measure(categories, &["toolIO", "outputChars"]).unwrap_or(0.0);
    let mut weights = vec![
        (
            "fixed",
            FIXED_CATEGORIES
                .iter()
                .fold(0.0, |sum, name| sum + chars(name)),
        ),
        ("person", history("userChars") + chars("attachedFiles")),
        (
            "model",
            history("assistantChars") + history("thinkingChars"),
        ),
        ("compaction", history("compactionSummaryChars")),
        ("unknown", chars("other")),
    ];
    let origins = ["cli_tools", "mcp_tools", "hub_tools"];
    let mut counts = [0.0_f64; 3];
    for name in credit_items
        .iter()
        .filter_map(|item| item.get("usedTools").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
    {
        let origin = classify_tool(name, None);
        for (count, candidate) in counts.iter_mut().zip(origins) {
            if candidate == origin {
                *count += 1.0;
            }
        }
    }
    let used: f64 = counts.iter().sum();
    if used == 0.0 {
        weights.push(("cli_tools", tool_io));
    } else {
        weights.extend(
            origins
                .into_iter()
                .zip(counts)
                .map(|(origin, count)| (origin, tool_io * count / used)),
        );
    }
    let total = weights.iter().fold(0.0, |sum, (_, weight)| sum + weight);
    if total > 0.0 {
        weights
            .into_iter()
            .map(|(origin, weight)| (origin, weight, total))
            .collect()
    } else {
        Vec::new()
    }
}

text_enum!(UsageQuotaModelScope { All = "all", Listed = "listed", Unknown = "unknown" });
text_enum!(UsageQuotaState { Available = "available", Low = "low", Exhausted = "exhausted", Cooldown = "cooldown", Unknown = "unknown" });
text_enum!(UsageQuotaUnit { Percent = "percent", Credits = "credits", Tokens = "tokens", Requests = "requests", Unknown = "unknown" });
text_enum!(UsageQuotaPoolScope { Account = "account", Binding = "binding" });
text_enum!(UsageQuotaIdentityConfidence { Verified = "verified", UnknownAccount = "unknown_account" });
text_enum!(UsageQuotaRejection { StaleBinding = "stale_binding", OutOfOrder = "out_of_order", Duplicate = "duplicate", ConflictingObservation = "conflicting_observation" });

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaWindow {
    pub id: String,
    pub unit: UsageQuotaUnit,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js::serialize_option",
        default
    )]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub used: Option<f64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js::serialize_option",
        default
    )]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub limit: Option<f64>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js::serialize_option",
        default
    )]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub remaining: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub resets_at: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "js::serialize_option",
        default
    )]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub duration_minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub status: Option<UsageQuotaState>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaSource {
    /// Always `native`: only native observations exist.
    #[cfg_attr(feature = "ts", ts(type = "\"native\""))]
    pub kind: String,
    pub adapter: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reference: Option<String>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaObservation {
    pub cli: String,
    pub provider: String,
    /// Opaque native identity, never an email, token or session id.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub account_ref: Option<String>,
    pub pool_id: String,
    /// Omitted by legacy and internal observations.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub model_scope: Option<UsageQuotaModelScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub model_ids: Option<Vec<String>>,
    pub observed_at: String,
    pub expires_at: String,
    pub source: UsageQuotaSource,
    pub windows: Vec<UsageQuotaWindow>,
    /// False when the native response omits a known constraint.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub complete: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub status: Option<UsageQuotaState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
}

/// Issued by the server before collection and retained through ingestion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaBinding {
    pub binding_id: String,
    pub binding_version: i64,
    pub cli: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_ref: Option<String>,
}

/// A constraint retained from an earlier native sample, with its original validity.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaWindowEvidence {
    pub window: UsageQuotaWindow,
    pub observed_at: String,
    pub expires_at: String,
    pub source: UsageQuotaSource,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaStatusEvidence {
    #[cfg_attr(feature = "ts", ts(type = "Exclude<UsageQuotaState, \"unknown\">"))]
    pub status: UsageQuotaState,
    pub observed_at: String,
    pub expires_at: String,
    pub source: UsageQuotaSource,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaSnapshot {
    pub id: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub account_ref: Option<String>,
    pub pool_id: String,
    pub scope: UsageQuotaPoolScope,
    pub identity_confidence: UsageQuotaIdentityConfidence,
    pub binding_ids: Vec<String>,
    pub clis: Vec<String>,
    pub model_scope: UsageQuotaModelScope,
    pub model_ids: Vec<String>,
    pub status: UsageQuotaState,
    pub observed_status: UsageQuotaState,
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
    pub observation: UsageQuotaObservation,
    pub last_known: Option<UsageQuotaObservation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub retained_windows: Option<Vec<UsageQuotaWindowEvidence>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub retained_status: Option<UsageQuotaStatusEvidence>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaTransition {
    pub id: String,
    pub pool_key: String,
    pub before: UsageQuotaState,
    pub after: UsageQuotaState,
    pub observed_at: String,
    pub binding_ids: Vec<String>,
    pub clis: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now: Option<String>,
}

#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaAvailability {
    pub status: UsageQuotaState,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<String>,
    pub pools: Vec<UsageQuotaSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageQuotaIngestResult {
    pub accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<UsageQuotaRejection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<UsageQuotaSnapshot>,
    pub transitions: Vec<UsageQuotaTransition>,
}
