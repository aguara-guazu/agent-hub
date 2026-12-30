//! What each session used of the models, as the files of its program tell it.

use std::sync::LazyLock;

use hub_contracts::error::check;
use hub_contracts::schema::{
    Schema, any, array, boolean, number, object, one_of, partial_record, string,
};
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::{Param, Row, Transaction};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::access::iso;
use super::prices::{self, Tokens};
use super::spending::years_before;
use crate::data::{js, object as value};
use crate::error::Result;
use crate::sql::exists;

/// The programs whose own files tell what they used.
pub(super) const PROGRAMS: &[&str] = &["claude_code", "codex_cli", "kiro"];
const ORIGINS: &[&str] = &[
    "model",
    "person",
    "cli_tools",
    "mcp_tools",
    "hub_tools",
    "fixed",
    "compaction",
    "unknown",
];
const DETAIL_MS: i64 = 90 * 86_400_000;
const HOUR_MS: i64 = 3_600_000;

/// Remembers which session of a program is which session of the chat. A name without a file of its
/// own does not serve.
pub(super) fn link(
    sql: &Transaction<'_>,
    session: &str,
    cli: &str,
    native: &str,
    source: &str,
) -> Result<()> {
    if !PROGRAMS.contains(&cli) || native.is_empty() || native.starts_with("tui:") {
        return Ok(());
    }
    sql.query(
        "INSERT INTO usage_session_links(hub_session_id,cli_kind,native_session_id,source) \
         VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        &[session.into(), cli.into(), native.into(), source.into()],
    )?;
    Ok(())
}

/// The links of the sessions that are older than their table.
pub(super) fn backfill(sql: &Transaction<'_>) -> Result<()> {
    for query in [
        "INSERT INTO usage_session_links(hub_session_id,cli_kind,native_session_id,source) SELECT \
         id,cli_kind,native_id,'hook' FROM chat_sessions WHERE cli_kind IN \
         ('claude_code','codex_cli','kiro') AND native_id IS NOT NULL AND native_id<>'' AND \
         native_id NOT LIKE 'tui:%' ON CONFLICT DO NOTHING",
        "INSERT INTO usage_session_links(hub_session_id,cli_kind,native_session_id,source) SELECT \
         m.session_id,s.cli_kind,m.runtime->>'native_id','fleet_runtime' FROM chat_team_members m \
         JOIN chat_sessions s ON s.id=m.session_id WHERE s.cli_kind IN \
         ('claude_code','codex_cli','kiro') AND m.runtime->>'native_id' IS NOT NULL AND \
         m.runtime->>'native_id'<>'' AND m.runtime->>'native_id' NOT LIKE 'tui:%' ON CONFLICT DO \
         NOTHING",
    ] {
        sql.query(query, &[])?;
    }
    Ok(())
}

/// Something that a session used: a request to the model, or a turn of a program that counts
/// credits.
#[derive(Clone, Debug, Deserialize)]
pub struct Used {
    dedupe_key: String,
    hub_session_id: String,
    native_session_id: String,
    pub cli_kind: String,
    model: Option<String>,
    occurred_at: String,
    unit: String,
    input: f64,
    output: f64,
    cache_write: f64,
    cache_write_1h: f64,
    cache_read: f64,
    credits: f64,
    context_tokens: Option<f64>,
    context_window: Option<f64>,
    context_pct: Option<f64>,
    compaction: bool,
    model_calls: f64,
    breakdown: Map<String, Value>,
    source: String,
}

/// How far a file was read.
#[derive(Clone, Debug, Deserialize)]
pub struct Cursor {
    hub_session_id: String,
    native_session_id: String,
    file_path: Option<String>,
    file_offset: f64,
    #[serde(default)]
    scan_state: Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Batch {
    pub agent_id: String,
    pub events: Vec<Used>,
    pub cursor: Option<Cursor>,
}

fn used() -> Schema {
    let amount = || number().min(0);
    object(vec![
        ("dedupe_key", string().min(1).max(300)),
        ("hub_session_id", string().min(1).max(200)),
        ("native_session_id", string().min(1).max(200)),
        ("cli_kind", one_of(PROGRAMS)),
        ("model", string().max(200).nullable()),
        ("occurred_at", string().datetime(false)),
        ("unit", one_of(&["tokens", "credits"])),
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
        ("breakdown", partial_record(ORIGINS, amount())),
        ("source", one_of(&["file", "acp"])),
    ])
    .strict()
}

pub(super) static BATCH: LazyLock<Schema> = LazyLock::new(|| {
    let cursor = object(vec![
        ("hub_session_id", string().min(1).max(200)),
        ("native_session_id", string().min(1).max(200)),
        ("file_path", string().max(4000).nullable()),
        ("file_offset", number().int().min(0)),
        ("scan_state", any()),
    ]);
    object(vec![
        ("agent_id", string().min(1).max(200)),
        ("events", array(used()).max(500)),
        ("cursor", cursor.strict().optional()),
    ])
    .strict()
});

/// The sessions of a program whose files are read, and how far.
pub fn links(sql: &Transaction<'_>, cli: &str) -> Result<JsValue> {
    let rows = sql.query(
        "SELECT hub_session_id,native_session_id,cli_kind,source,file_path,file_offset,scan_state \
         FROM usage_session_links WHERE cli_kind=$1 ORDER BY \
         cli_kind,hub_session_id,native_session_id",
        &[cli.into()],
    )?;
    let told = |row: &Row| {
        let text = |key: &str| row.text(key).map_or(JsValue::Null, js);
        let state = row.json("scan_state")?.cloned().unwrap_or(JsValue::Null);
        let offset = row.number("file_offset").unwrap_or_default();
        Ok(value([
            ("hub_session_id", text("hub_session_id")),
            ("native_session_id", text("native_session_id")),
            ("cli_kind", text("cli_kind")),
            ("source", text("source")),
            ("file_path", text("file_path")),
            ("file_offset", JsValue::Number(offset)),
            ("scan_state", state),
        ]))
    };
    let rows: Result<Vec<_>> = rows.iter().map(told).collect();
    Ok(JsValue::Array(rows?))
}

/// Counts once what each batch brings, and with it how far the file was read. All of it is of
/// sessions that are known, or none is taken.
pub fn ingest(
    sql: &Transaction<'_>,
    cli: &str,
    events: &[Used],
    cursor: Option<&Cursor>,
) -> Result<f64> {
    let mut known: Vec<(&str, &str)> = Vec::new();
    for event in events {
        let pair = (&*event.hub_session_id, &*event.native_session_id);
        if known.contains(&pair) {
            continue;
        }
        let query = "SELECT 1 AS ok FROM usage_session_links WHERE hub_session_id=$1 AND \
                     native_session_id=$2 AND cli_kind=$3";
        let linked = exists(sql, query, &[pair.0.into(), pair.1.into(), cli.into()])?;
        check(
            linked,
            "Hay consumo de una sesión sin vínculo con el Hub",
            409,
        )?;
        known.push(pair);
    }
    let mut inserted = 0.0;
    for event in events {
        if count(sql, event)? {
            inserted += 1.0;
        }
    }
    if let Some(cursor) = cursor {
        sql.query(
            "UPDATE usage_session_links SET file_path=$3,file_offset=$4,scan_state=$5 WHERE \
             hub_session_id=$1 AND native_session_id=$2 AND cli_kind=$6",
            &[
                cursor.hub_session_id.as_str().into(),
                cursor.native_session_id.as_str().into(),
                cursor.file_path.as_deref().into(),
                cursor.file_offset.into(),
                Param::Json(JsValue::from(&cursor.scan_state)),
                cli.into(),
            ],
        )?;
    }
    Ok(inserted)
}

/// An event with what follows from its model.
struct Counted<'a> {
    event: &'a Used,
    hour: String,
    percent: Option<f64>,
    cost: Option<f64>,
}

impl Counted<'_> {
    fn unpriced(&self) -> f64 {
        f64::from(u8::from(self.event.unit == "tokens" && self.cost.is_none()))
    }
}

/// `false` when it was already counted.
fn count(sql: &Transaction<'_>, event: &Used) -> Result<bool> {
    let at = parse_date(&event.occurred_at).unwrap_or_default();
    let model = event.model.as_deref().filter(|model| !model.is_empty());
    let window = event
        .context_window
        .or_else(|| model.and_then(prices::window));
    let percent = event.context_pct.or_else(|| {
        let (window, context) = (
            window.filter(|window| *window > 0.0)?,
            event.context_tokens?,
        );
        Some(context / window * 100.0)
    });
    let tokens = Tokens {
        input: event.input,
        output: event.output,
        cache_read: event.cache_read,
        cache_write: event.cache_write,
        cache_write_long: event.cache_write_1h,
        context: event.context_tokens,
    };
    let in_tokens = event.unit == "tokens";
    // What used nothing costs nothing, even without a known model.
    let nothing =
        in_tokens && event.input + event.output + event.cache_write + event.cache_read == 0.0;
    let priced = model.filter(|_| in_tokens && !nothing);
    let (cost, price) = match priced.and_then(|model| prices::cost(model, at, &tokens)) {
        Some((cost, price)) => (Some(cost), Some(price)),
        None => (nothing.then_some(0.0), None),
    };
    let new = exists(
        sql,
        "INSERT INTO usage_consumption_events(dedupe_key,hub_session_id,native_session_id,\
         cli_kind,model,occurred_at,unit,input,output,cache_write,cache_write_1h,cache_read,\
         credits,cost_usd,price_ref,context_tokens,context_window,context_pct,compaction,\
         model_calls,breakdown,source) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22) \
         ON CONFLICT(dedupe_key) DO NOTHING RETURNING dedupe_key",
        &[
            event.dedupe_key.as_str().into(),
            event.hub_session_id.as_str().into(),
            event.native_session_id.as_str().into(),
            event.cli_kind.as_str().into(),
            event.model.as_deref().into(),
            iso(at).into(),
            event.unit.as_str().into(),
            event.input.into(),
            event.output.into(),
            event.cache_write.into(),
            event.cache_write_1h.into(),
            event.cache_read.into(),
            event.credits.into(),
            cost.into(),
            price.into(),
            event.context_tokens.into(),
            window.into(),
            percent.into(),
            event.compaction.into(),
            event.model_calls.into(),
            Param::Json(JsValue::from(&Value::Object(event.breakdown.clone()))),
            event.source.as_str().into(),
        ],
    )?;
    if new {
        let counted = Counted {
            event,
            hour: iso_string(at - at.rem_euclid(HOUR_MS)).unwrap_or_default(),
            percent,
            cost,
        };
        add_to_hour(sql, &counted)?;
        add_to_origins(sql, &counted)?;
    }
    Ok(new)
}

fn add_to_hour(sql: &Transaction<'_>, counted: &Counted<'_>) -> Result<()> {
    let event = counted.event;
    let peak = |column: &str| {
        let old = format!("usage_consumption_hourly.{column}");
        format!(
            "{column}=CASE WHEN {old} IS NULL THEN excluded.{column} WHEN excluded.{column} IS \
             NULL THEN {old} ELSE MAX({old},excluded.{column}) END"
        )
    };
    let sums: Vec<String> = [
        "input",
        "output",
        "cache_write",
        "cache_read",
        "credits",
        "cost_usd",
        "unpriced_events",
        "events",
        "model_calls",
        "compactions",
    ]
    .iter()
    .map(|column| format!("{column}=usage_consumption_hourly.{column}+excluded.{column}"))
    .collect();
    let query = format!(
        "INSERT INTO usage_consumption_hourly(hour,hub_session_id,native_session_id,cli_kind,\
         model,unit,input,output,cache_write,cache_read,credits,cost_usd,unpriced_events,events,\
         model_calls,compactions,context_peak_tokens,context_peak_pct) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,1,$14,$15,$16,$17) ON \
         CONFLICT(hour,hub_session_id,native_session_id,model) DO UPDATE SET {},{},{}",
        sums.join(","),
        peak("context_peak_tokens"),
        peak("context_peak_pct"),
    );
    sql.query(
        &query,
        &[
            counted.hour.as_str().into(),
            event.hub_session_id.as_str().into(),
            event.native_session_id.as_str().into(),
            event.cli_kind.as_str().into(),
            event.model.as_deref().unwrap_or_default().into(),
            event.unit.as_str().into(),
            event.input.into(),
            event.output.into(),
            event.cache_write.into(),
            event.cache_read.into(),
            event.credits.into(),
            counted.cost.unwrap_or_default().into(),
            counted.unpriced().into(),
            event.model_calls.into(),
            f64::from(u8::from(event.compaction)).into(),
            event.context_tokens.into(),
            counted.percent.into(),
        ],
    )?;
    Ok(())
}

/// The cost of an event, shared among where its tokens came from.
fn add_to_origins(sql: &Transaction<'_>, counted: &Counted<'_>) -> Result<()> {
    let event = counted.event;
    let amount = |amount: &Value| amount.as_f64().unwrap_or_default();
    let total: f64 = event.breakdown.values().map(amount).sum();
    for (origin, part) in &event.breakdown {
        let part = amount(part);
        let share = match counted.cost {
            Some(cost) if total > 0.0 => cost * part / total,
            _ => 0.0,
        };
        sql.query(
            "INSERT INTO usage_consumption_hourly_origin(hour,hub_session_id,native_session_id,\
             origin,unit,amount,cost_usd,events,unpriced_events) VALUES($1,$2,$3,$4,$5,$6,$7,1,$8) \
             ON CONFLICT(hour,hub_session_id,native_session_id,origin) DO UPDATE SET \
             amount=usage_consumption_hourly_origin.amount+excluded.amount,\
             cost_usd=usage_consumption_hourly_origin.cost_usd+excluded.cost_usd,\
             events=usage_consumption_hourly_origin.events+1,\
             unpriced_events=usage_consumption_hourly_origin.unpriced_events+\
             excluded.unpriced_events",
            &[
                counted.hour.as_str().into(),
                event.hub_session_id.as_str().into(),
                event.native_session_id.as_str().into(),
                origin.as_str().into(),
                event.unit.as_str().into(),
                part.into(),
                share.into(),
                counted.unpriced().into(),
            ],
        )?;
    }
    Ok(())
}

/// The detail lasts ninety days and the totals of each hour three years.
pub fn prune(sql: &Transaction<'_>, now: i64) -> Result<()> {
    let detail = [iso(now - DETAIL_MS).into()];
    let query = "DELETE FROM usage_consumption_events WHERE occurred_at<$1";
    sql.query(query, &detail)?;
    let totals = [iso(years_before(now, 3)).into()];
    for table in [
        "usage_consumption_hourly",
        "usage_consumption_hourly_origin",
    ] {
        sql.query(&format!("DELETE FROM {table} WHERE hour<$1"), &totals)?;
    }
    Ok(())
}
