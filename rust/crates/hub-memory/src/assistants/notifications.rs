//! The notices of the inbox: which cases are due, how they are grouped and what was already shown.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::assistants::PROFILE;
use hub_js::{JsValue, iso_string, parse_date, stringify};
use hub_store::{Param, Transaction};
use regress::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::agenda::{Agenda, ReadCalendar, Upcoming, notification_agenda, proximity};
use super::cases::{recent_contract, recent_jira};
use super::clock::local_clock;
use super::portfolio::read_policy;
use crate::data::{Data, head, list, object, string, to_text, truthy};
use crate::error::Result;
use crate::sql;
use crate::store::Store;

const MINUTE: i64 = 60_000;
const LEASE_MS: i64 = 90_000;

const TRACKED: &str = "p.config->>'active'=1 AND e.data->>'memory_state' IS NOT 'archived' AND e.id NOT IN (SELECT project_id FROM archived_projects)";

/// Whether a module is on.
pub type Enabled = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone)]
struct Member {
    id: String,
    kind: JsValue,
    revision: JsValue,
    day: String,
    turn: f64,
}

impl Member {
    fn to_js(&self) -> JsValue {
        object([
            ("id", told(&self.id)),
            ("kind", self.kind.clone()),
            ("revision", self.revision.clone()),
            ("day", told(&self.day)),
            ("turn", JsValue::Number(self.turn)),
        ])
    }
}

/// An entry of a notice with what orders it.
struct Entry {
    value: JsValue,
    id: String,
    severity: f64,
    priority: f64,
}

struct Candidate {
    entry: Entry,
    member: Member,
    eligible_at: i64,
    repeat: bool,
}

fn told(text: &str) -> JsValue {
    JsValue::String(text.into())
}

fn field(value: &JsValue, key: &str) -> JsValue {
    value.get(key).cloned().unwrap_or(JsValue::Null)
}

fn number(value: Option<&JsValue>) -> f64 {
    match value {
        Some(JsValue::Number(number)) => *number,
        Some(JsValue::Bool(flag)) => f64::from(u8::from(*flag)),
        _ => 0.0,
    }
}

/// `value || ''`.
fn or_empty(value: Option<&JsValue>) -> String {
    value
        .filter(|v| truthy(Some(v)))
        .map(to_text)
        .unwrap_or_default()
}

/// The text of `value` in one line of at most `max` UTF-16 units.
fn one_line(value: &str, max: usize) -> String {
    let space = |c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}');
    let words: Vec<&str> = value.split(space).filter(|word| !word.is_empty()).collect();
    head(&words.join(" "), max).to_string_lossy()
}

fn source_label(row: &JsValue) -> String {
    let kind = string(row.get("kind")).unwrap_or_default();
    match kind.as_str() {
        "slack" => {
            let source = Data::new(row.get("source"));
            let channel = ["channel_name", "channel"]
                .iter()
                .map(|name| or_empty(source.get(name)))
                .find(|name| !name.is_empty());
            format!("Slack · {}", channel.as_deref().unwrap_or("canal"))
        }
        "jira" => "Jira".to_owned(),
        "meeting" => "Calendario".to_owned(),
        "contract" => "Notion".to_owned(),
        "pr" => "GitHub PR".to_owned(),
        _ => "Microtarea".to_owned(),
    }
}

/// What the blocked or overdue tickets named in a Slack thread say about its case.
fn slack_deadlines(
    sql: &Transaction<'_>,
    rows: &[JsValue],
    day: &str,
    as_of: &str,
) -> Result<HashMap<String, String>> {
    static KEY: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\b[A-Z][A-Z0-9_]{0,19}-\d{1,9}\b").ok());
    let mut by_case: Vec<(&JsValue, Vec<String>)> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut known: HashSet<String> = HashSet::new();
    for row in rows {
        if string(row.get("kind")).as_deref() != Some("slack") {
            continue;
        }
        let source = Data::new(row.get("source"));
        let text = source.get("text").map(to_text).unwrap_or_default();
        let found = KEY.iter().flat_map(|key| key.find_iter(&text));
        let found: Vec<String> = found
            .filter_map(|hit| text.get(hit.range()).map(str::to_owned))
            .collect();
        for key in &found {
            if known.insert(key.clone()) {
                keys.push(key.clone());
            }
        }
        if !found.is_empty() {
            by_case.push((row, found));
        }
    }
    let mut result = HashMap::new();
    if keys.is_empty() {
        return Ok(result);
    }
    let query = format!(
        "SELECT c.project_id,c.source->>'issue_key' AS external_key,c.source->>'status' AS status,c.source->>'due_at' AS due_at
    FROM assistant_cases c WHERE c.kind='jira' AND c.state='open' AND {}
    AND c.source->>'issue_key' IN (SELECT value FROM json_each($1))
    AND (c.source->>'status'='blocked' OR substr(c.source->>'due_at',1,10)<=$2)",
        recent_jira("$3", "c")
    );
    let tasks = sql.query(&query, &[list(&keys), day.into(), as_of.into()])?;
    let tasks = tasks.iter().map(sql::json).collect::<Result<Vec<_>>>()?;
    for (row, matches) in by_case {
        let task = tasks.iter().find(|task| {
            task.get("project_id") == row.get("project_id")
                && string(task.get("external_key")).is_some_and(|key| matches.contains(&key))
        });
        let Some(task) = task else { continue };
        let tail = match string(task.get("status")).as_deref() {
            Some("blocked") => " que está bloqueada.".to_owned(),
            _ => {
                let due = to_text(&field(task, "due_at"));
                let day = head(&due, 10).to_string_lossy();
                format!(" con vencimiento el {day}.")
            }
        };
        let key = string(task.get("external_key")).unwrap_or_default();
        let id = string(row.get("id")).unwrap_or_default();
        result.insert(id, format!("El hilo menciona {key}{tail}"));
    }
    Ok(result)
}

fn entry_of(row: &JsValue, event: Option<&Upcoming>, now: i64, deadline: Option<&str>) -> Entry {
    let kind = string(row.get("kind")).unwrap_or_default();
    let state = string(row.get("state")).unwrap_or_default();
    let source = Data::new(row.get("source"));
    let calendar = event.map(|event| format!("{} en {} min", event.title, event.minutes));
    let severity = number(row.get("score"));
    let own = field(row, "reason");
    let reason = match state.as_str() {
        "sent" => "Respuesta enviada a Slack.".to_owned(),
        "uncertain" => format!("Slack todavía no confirmó el envío. {}", to_text(&own)),
        _ => or_empty(Some(&own)),
    };
    let slack_open = kind == "slack" && state == "open";
    let asked = source.string("at").and_then(|at| parse_date(&at));
    let waited = asked
        .filter(|_| slack_open)
        .map_or(0, |at| (now - at).div_euclid(MINUTE).max(0));
    let waiting = (waited > 0).then(|| format!("Sin respuesta hace {waited} min."));
    let context = [Some(reason), deadline.map(str::to_owned), waiting];
    let context: Vec<String> = context
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
    let downstream = matches!(source.get("downstream"), Some(JsValue::Array(items)) if !items.is_empty())
        || matches!(source.get("downstream"), Some(text @ JsValue::String(_)) if truthy(Some(text)));
    let mut priority = severity * 10.0 + proximity(event);
    if kind == "slack" && source.truthy("question") {
        priority += 3.0;
    }
    if downstream {
        priority += 3.0;
    }
    if deadline.is_some() {
        priority += 15.0;
    }
    priority += match waited {
        120.. => 5.0,
        30.. => 2.0,
        _ => 0.0,
    };
    let case = row.get("case_id").filter(|id| truthy(Some(id)));
    let project = to_text(&field(row, "project_id"));
    let route = match case {
        None if kind == "work" => format!("/assistants?project={project}"),
        _ => format!(
            "/assistants/{}",
            to_text(&case.cloned().unwrap_or_else(|| field(row, "id")))
        ),
    };
    let suggestion = match slack_open {
        true => one_line(&row.get("draft").map(draft_text).unwrap_or_default(), 240),
        false => String::new(),
    };
    let value = object([
        ("id", field(row, "id")),
        ("project_id", field(row, "project_id")),
        ("project", field(row, "project")),
        ("revision", field(row, "revision")),
        ("kind", field(row, "kind")),
        ("source", told(&source_label(row))),
        ("title", field(row, "title")),
        ("reason", told(&one_line(&context.join(" "), 600))),
        ("suggestion", told(&suggestion)),
        ("url", told(&or_empty(source.get("url")))),
        ("severity", JsValue::Number(severity)),
        (
            "calendar",
            calendar.map_or(JsValue::Null, |text| told(&text)),
        ),
        ("priority", JsValue::Number(priority)),
        ("route", told(&route)),
    ]);
    Entry {
        value,
        id: to_text(&field(row, "id")),
        severity,
        priority,
    }
}

/// `String(value ?? '')`.
fn draft_text(value: &JsValue) -> String {
    match value {
        JsValue::Null => String::new(),
        value => to_text(value),
    }
}

/// An identifier of the batch that the same members always give.
fn receipt_id(members: &[Member]) -> String {
    let mut sorted: Vec<&Member> = members.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let value = JsValue::Array(sorted.iter().map(|member| member.to_js()).collect());
    let digest = Sha256::digest(stringify(&value).as_bytes());
    let mut bytes = [0u8; 16];
    bytes
        .iter_mut()
        .zip(digest.iter())
        .for_each(|(to, from)| *to = *from);
    bytes[6] = (bytes[6] & 15) | 80;
    bytes[8] = (bytes[8] & 63) | 128;
    uuid::Uuid::from_bytes(bytes).to_string()
}

fn describe(chosen: &[Candidate], pending: usize, delivery: &str) -> Option<(JsValue, JsValue)> {
    let first = chosen.first()?;
    let entry = &first.entry.value;
    let single = chosen.len() == 1;
    let original = single && first.member.turn == 1.0;
    let text = |value: &JsValue, key: &str| to_text(&field(value, key));
    let summary = |entry: &JsValue| {
        let title = [
            text(entry, "source"),
            text(entry, "project"),
            text(entry, "title"),
        ]
        .join(" · ");
        format!(
            "{} — {}",
            one_line(&title, 115),
            one_line(&text(entry, "reason"), 130)
        )
    };
    let id: JsValue = match original {
        true => field(entry, "id"),
        false => told(delivery),
    };
    let revision = match original {
        true => field(entry, "revision"),
        false => JsValue::Number(1.0),
    };
    let route = match single {
        true => text(entry, "route"),
        false => format!("/assistants?notice={delivery}"),
    };
    let title = match single {
        true => format!(
            "{} · {}/10 · {}",
            text(entry, "project"),
            text(entry, "severity"),
            text(entry, "source")
        ),
        false => {
            let highest = chosen
                .iter()
                .map(|c| c.entry.severity)
                .fold(f64::NEG_INFINITY, f64::max);
            format!(
                "{} asuntos de proyectos · {}/10",
                chosen.len(),
                to_text(&JsValue::Number(highest))
            )
        }
    };
    let lines: Vec<String> = chosen
        .iter()
        .take(3)
        .map(|candidate| {
            let entry = &candidate.entry.value;
            match or_empty(entry.get("calendar")) {
                calendar if calendar.is_empty() => summary(entry),
                calendar => format!("{} · {}", summary(entry), one_line(&calendar, 70)),
            }
        })
        .collect();
    let mut body = lines.join("\n");
    if chosen.len() > 3 {
        body.push_str(&format!("\n+{} en la bandeja", chosen.len() - 3));
    }
    let suggestion = or_empty(entry.get("suggestion"));
    if single && !suggestion.is_empty() {
        body.push_str(&format!("\nSugerencia: {suggestion}"));
    }
    let entries = JsValue::Array(chosen.iter().map(|c| c.entry.value.clone()).collect());
    let notice = object([
        ("id", id.clone()),
        ("revision", revision.clone()),
        ("delivery_id", told(delivery)),
        ("route", told(&route)),
        ("title", told(&title)),
        ("body", told(&body)),
        ("pending_count", JsValue::Number(pending as f64)),
        ("entries", entries),
    ]);
    Some((notice, object([("id", id), ("revision", revision)])))
}

/// The cases and finished work a notice may be about; with `ids`, the ones of a batch.
fn attention_rows(
    sql: &Transaction<'_>,
    work: bool,
    date: &str,
    as_of: &str,
    jira: bool,
    ids: Option<&[String]>,
) -> Result<Vec<JsValue>> {
    let only = if ids.is_some() {
        " AND c.id IN (SELECT value FROM json_each($4))"
    } else {
        ""
    };
    let mut params: Vec<Param> = vec![date.into(), as_of.into(), jira.into()];
    if let Some(ids) = ids {
        params.push(list(ids));
    }
    let due = if ids.is_some() {
        ""
    } else {
        "AND (c.state='open' OR c.notified_revision<c.revision)"
    };
    let (ticket, contract) = (recent_jira("$2", "c"), recent_contract("$2", "c"));
    let query = format!(
        "SELECT c.*,e.title AS project,p.config,d.presentations,d.last_at FROM assistant_cases c
    JOIN assistant_profiles p ON p.project_id=c.project_id JOIN entities e ON e.id=c.project_id
    LEFT JOIN assistant_notice_days d ON d.item_id=c.id AND d.local_day=$1 WHERE {TRACKED}
    AND (c.kind<>'jira' OR ($3=1 AND {ticket}))
    AND (c.kind<>'contract' OR ($3=1 AND {contract}))
    AND c.state IN ('open','sent','uncertain') AND coalesce(c.source->>'dismissed',0)=0 {due} {only}"
    );
    let mut rows = sql.query(&query, &params)?;
    if work {
        let ticket = recent_jira("$2", "origin");
        let contract = recent_contract("$2", "origin");
        let due = if ids.is_some() {
            ""
        } else {
            "AND c.notified_attempt<c.attempts"
        };
        let query = format!(
            "SELECT c.id,c.case_id,c.project_id,c.objective AS title,c.attempts AS revision,c.state,c.notified_attempt AS notified_revision,
    'work' AS kind,CASE WHEN c.state='blocked' THEN 6 ELSE 4 END AS score,c.updated_at AS notify_after,
    coalesce(c.result->>'summary',c.objective) AS reason,'{{}}' AS \"source:json\",e.title AS project,p.config,d.presentations,d.last_at
    FROM assistant_work c JOIN assistant_profiles p ON p.project_id=c.project_id JOIN entities e ON e.id=c.project_id
    LEFT JOIN assistant_notice_days d ON d.item_id=c.id AND d.local_day=$1 WHERE {TRACKED}
    AND NOT EXISTS(SELECT 1 FROM assistant_cases origin WHERE origin.id=c.case_id AND origin.kind='jira'
      AND (origin.state<>'open' OR $3=0 OR NOT ({ticket})))
    AND NOT EXISTS(SELECT 1 FROM assistant_cases origin WHERE origin.id=c.case_id AND origin.kind='contract'
      AND (origin.state<>'open' OR $3=0 OR NOT ({contract})))
    AND c.state IN ('done','blocked') {due} {only}"
        );
        rows.extend(sql.query(&query, &params)?);
    }
    rows.iter().map(sql::json).collect()
}

fn minutes(policy: &Value, key: &str) -> f64 {
    policy[key].as_f64().unwrap_or_default()
}

/// What one pass of [`NotificationQueue::next`] reads besides the database.
struct Pass {
    now: i64,
    agenda: Agenda,
    consumer: Option<String>,
    work: bool,
    jira: bool,
    connections: bool,
}

/// The notice that is due, booked in its batch. Empty when nothing may interrupt now.
fn book(sql: &Transaction<'_>, pass: &Pass, config: &Value) -> Result<Vec<JsValue>> {
    let policy = &config["notifications"];
    let now = pass.now;
    let iso = |at: i64| iso_string(at).unwrap_or_default();
    let zoned = PROFILE.parse(Some(&json!({ "timezone": config["timezone"] })))?;
    let day = local_clock(&zoned, now)
        .ok_or_else(ContractError::internal)?
        .date;
    let query = "SELECT id,consumer,members FROM assistant_notice_batches WHERE presented_at IS NULL AND lease_until>$1 ORDER BY created_at LIMIT 1";
    let lease = sql::one(sql, query, &[iso(now).into()])?
        .map(|row| sql::json(&row))
        .transpose()?;
    if let (Some(lease), Some(consumer)) = (&lease, &pass.consumer)
        && string(lease.get("consumer")).as_ref() != Some(consumer)
    {
        return Ok(Vec::new());
    }
    let query = "SELECT (SELECT max(presented_at) FROM assistant_notice_batches) AS last_at,
          count(*) AS groups,coalesce(sum(json_array_length(members)),0) AS items
          FROM assistant_notice_batches WHERE presented_at>$1";
    let recent = sql::one(sql, query, &[iso(now - 60 * MINUTE).into()])?;
    let last = recent.as_ref().and_then(|row| row.text("last_at"));
    let since = match last.filter(|text| !text.is_empty()).and_then(parse_date) {
        Some(at) => (now - at) as f64 / MINUTE as f64,
        None => f64::INFINITY,
    };
    let rows = attention_rows(sql, pass.work, &day, &iso(now), pass.jira, None)?;
    let deadlines = match pass.jira {
        true => slack_deadlines(sql, &rows, &day, &iso(now))?,
        false => HashMap::new(),
    };
    let daily = minutes(policy, "daily_limit");
    let mut candidates: Vec<Candidate> = Vec::new();
    for row in &rows {
        let kind = string(row.get("kind")).unwrap_or_default();
        if (kind == "slack" || kind == "pr") && !pass.connections {
            continue;
        }
        let profile = PROFILE.parse(Some(&field(row, "config").to_serde()))?;
        let repeat = string(row.get("state")).as_deref() == Some("open");
        let shown = number(row.get("presentations"));
        let working = local_clock(&profile, now).is_some_and(|clock| clock.working);
        let low = repeat && number(row.get("score")) < minutes(&profile, "threshold");
        if !working || Data::new(row.get("source")).truthy("deferred") || low {
            continue;
        }
        let revision = number(row.get("revision"));
        if (!repeat && number(row.get("notified_revision")) >= revision) || shown >= daily {
            continue;
        }
        let parsed = |key: &str| string(row.get(key)).and_then(|at| parse_date(&at));
        let ready = match kind.as_str() {
            "work" => 0,
            _ => parsed("notify_after").unwrap_or_default(),
        };
        let reminded = match shown > 0.0 {
            true => {
                let wait =
                    minutes(policy, "reminder_minutes") * MINUTE as f64 * 2f64.powf(shown - 1.0);
                parsed("last_at").map_or(0, |at| at.saturating_add(wait as i64))
            }
            false => 0,
        };
        let eligible_at = ready.max(reminded);
        if now < eligible_at {
            continue;
        }
        let id = to_text(&field(row, "id"));
        let project = to_text(&field(row, "project_id"));
        let entry = entry_of(
            row,
            pass.agenda.upcoming.get(&project),
            now,
            deadlines.get(&id).map(String::as_str),
        );
        let member = Member {
            id,
            kind: field(row, "kind"),
            revision: field(row, "revision"),
            day: day.clone(),
            turn: shown + 1.0,
        };
        candidates.push(Candidate {
            entry,
            member,
            eligible_at,
            repeat,
        });
    }
    let pending = candidates.len();
    let count = |name: &str| sql::count(recent.as_ref(), name);
    let load = (pending as f64).max(count("items"));
    let groups = count("groups");
    let multiplier = if groups >= 3.0 || load >= 16.0 {
        4.0
    } else if groups >= 2.0 || load >= 8.0 {
        2.0
    } else {
        1.0
    };
    let base = minutes(policy, "cooldown_minutes");
    let cooldown = match policy["adaptive_cooldown"] == true {
        true => (base * multiplier).min(base.max(60.0)),
        false => base,
    };
    let interrupts = policy["interrupt_severity"].as_f64();
    let pauses = policy["pause_in_meetings"] == true;
    let free = !pass.agenda.busy && !pass.agenda.unverified;
    let mut available: Vec<Candidate> = candidates
        .into_iter()
        .filter(|c| {
            let critical = interrupts.is_some_and(|least| c.entry.severity >= least);
            let wait = match critical && (!c.repeat || c.member.turn == 1.0) {
                true => base.min(5.0),
                false => cooldown,
            };
            (!pauses || free || critical) && since >= wait
        })
        .collect();
    available.sort_by(|a, b| {
        b.entry
            .priority
            .partial_cmp(&a.entry.priority)
            .unwrap_or(Ordering::Equal)
            .then(a.eligible_at.cmp(&b.eligible_at))
            .then_with(|| a.entry.id.cmp(&b.entry.id))
    });
    if let Some(lease) = &lease {
        let held = match lease.get("members") {
            Some(JsValue::Array(members)) => members.as_slice(),
            _ => &[],
        };
        let position = |member: &JsValue| {
            let id = string(member.get("id"))?;
            available.iter().position(|c| c.member.id == id)
        };
        let places: Vec<usize> = held.iter().filter_map(position).collect();
        let lease_id = string(lease.get("id")).unwrap_or_default();
        let members: Vec<Member> = places
            .iter()
            .filter_map(|at| available.get(*at).map(|c| c.member.clone()))
            .collect();
        if places.len() == held.len() && receipt_id(&members) == lease_id {
            let mut taken: Vec<Option<Candidate>> = available.into_iter().map(Some).collect();
            available = places
                .iter()
                .filter_map(|at| taken.get_mut(*at).and_then(Option::take))
                .collect();
        } else if pass.consumer.is_some() {
            sql.query(
                "UPDATE assistant_notice_batches SET lease_until=NULL,consumer=NULL WHERE id=$1",
                &[lease_id.into()],
            )?;
        }
    }
    let members: Vec<Member> = available.iter().map(|c| c.member.clone()).collect();
    let id = receipt_id(&members);
    let Some((notice, key)) = describe(&available, pending, &id) else {
        return Ok(Vec::new());
    };
    let members = JsValue::Array(members.iter().map(Member::to_js).collect());
    sql.query(
        "INSERT INTO assistant_notice_batches(id,notice_id,revision,members,created_at) VALUES($1,$2,$3,$4,$5)
        ON CONFLICT(id) DO NOTHING",
        &[
            id.as_str().into(),
            sql::param(key.get("id")),
            sql::param(key.get("revision")),
            Param::Json(members),
            iso(now).into(),
        ],
    )?;
    if let Some(consumer) = &pass.consumer {
        sql.query(
            "UPDATE assistant_notice_batches SET consumer=$2,lease_until=$3 WHERE id=$1 AND presented_at IS NULL",
            &[
                id.as_str().into(),
                consumer.as_str().into(),
                iso(now + LEASE_MS).into(),
            ],
        )?;
    }
    Ok(vec![notice])
}

/// Counts the presentation of the batch behind a notice, once.
fn present(
    sql: &Transaction<'_>,
    now: &str,
    id: &str,
    revision: f64,
    delivery: Option<&str>,
) -> Result<()> {
    let query = "SELECT id,presented_at,members FROM assistant_notice_batches WHERE notice_id=$1 AND revision=$2
        AND ($3 IS NULL OR id=$3) ORDER BY created_at DESC LIMIT 1";
    let delivery = delivery.map_or(Param::Null, Into::into);
    let found = sql::one(sql, query, &[id.into(), Param::Number(revision), delivery])?;
    let Some(batch) = found.map(|row| sql::json(&row)).transpose()? else {
        return Ok(());
    };
    if truthy(batch.get("presented_at")) {
        return Ok(());
    }
    let limit = minutes(&read_policy(sql)?.config["notifications"], "daily_limit");
    let members = match batch.get("members") {
        Some(JsValue::Array(members)) => members.as_slice(),
        _ => &[],
    };
    for member in members {
        let item = sql::param(member.get("id"));
        sql.query(
            "INSERT INTO assistant_notice_days(item_id,local_day,presentations,last_at,capped_at) VALUES($1,$2,1,$3,CASE WHEN $4=1 THEN $3 END)
          ON CONFLICT(item_id,local_day) DO UPDATE SET presentations=presentations+1,last_at=excluded.last_at,
          capped_at=CASE WHEN presentations+1 >= $4 THEN excluded.last_at ELSE capped_at END WHERE presentations < $5",
            &[
                item.clone(),
                sql::param(member.get("day")),
                now.into(),
                Param::Number(limit),
                sql::param(member.get("turn")),
            ],
        )?;
        let update = match string(member.get("kind")).as_deref() {
            Some("work") => {
                "UPDATE assistant_work SET notified_attempt=max(notified_attempt,$2) WHERE id=$1 AND attempts>=$2"
            }
            _ => {
                "UPDATE assistant_cases SET notified_revision=max(notified_revision,$2) WHERE id=$1 AND revision>=$2"
            }
        };
        sql.query(update, &[item, sql::param(member.get("revision"))])?;
    }
    sql.query(
        "UPDATE assistant_notice_batches SET presented_at=$2,lease_until=NULL WHERE id=$1",
        &[sql::param(batch.get("id")), now.into()],
    )?;
    sql.query(
        "DELETE FROM assistant_notice_batches WHERE created_at<strftime('%Y-%m-%dT%H:%M:%fZ',$1,'-35 days')",
        &[now.into()],
    )?;
    Ok(())
}

pub struct NotificationQueue {
    store: Store,
    enabled: Enabled,
    calendar: Option<Arc<dyn ReadCalendar>>,
}

impl NotificationQueue {
    pub fn new(store: Store, enabled: Enabled, calendar: Option<Arc<dyn ReadCalendar>>) -> Self {
        Self {
            store,
            enabled,
            calendar,
        }
    }

    /// The meetings as they are at `date`.
    pub async fn agenda(&self, date: i64) -> Result<Agenda> {
        let clock = self.store.context.clock.clone();
        notification_agenda(
            &self.store,
            date,
            (self.enabled)("connections"),
            self.calendar.clone(),
            move || clock.now_ms(),
        )
        .await
    }

    fn on(&self) -> bool {
        (self.enabled)("assistants") && (self.enabled)("memory")
    }

    /// The notice due now. A `consumer` holds it for a while so that only one shows it.
    pub async fn next(&self, consumer: Option<String>) -> Result<Vec<JsValue>> {
        if !self.on() {
            return Ok(Vec::new());
        }
        let query = format!(
            "SELECT 1 FROM assistant_profiles p JOIN entities e ON e.id=p.project_id WHERE {TRACKED} LIMIT 1"
        );
        let tracking = self
            .store
            .read(move |sql| sql::exists(sql, &query, &[]))
            .await?;
        if !tracking {
            return Ok(Vec::new());
        }
        let agenda = self.agenda(self.store.context.clock.now_ms()).await?;
        let (clock, enabled) = (self.store.context.clock.clone(), self.enabled.clone());
        sql::write(&self.store.context.db, move |sql| {
            let now = clock.now_ms();
            let config = read_policy(sql)?.config;
            if !enabled("assistants") || !enabled("memory") {
                return Ok(Vec::new());
            }
            let pass = Pass {
                now,
                agenda,
                consumer: consumer.filter(|name| !name.is_empty()),
                work: enabled("agents"),
                jira: enabled("connections") && enabled("mcp"),
                connections: enabled("connections"),
            };
            book(sql, &pass, &config)
        })
        .await
    }

    /// Records that a notice was shown.
    pub async fn seen(&self, id: String, revision: f64, delivery: Option<String>) -> Result<()> {
        let clock = self.store.context.clock.clone();
        sql::write(&self.store.context.db, move |sql| {
            let now = iso_string(clock.now_ms()).unwrap_or_default();
            present(sql, &now, &id, revision, delivery.as_deref())
        })
        .await
    }

    /// The entries of a batch that still ask for attention.
    pub async fn detail(&self, id: String) -> Result<JsValue> {
        let query = "SELECT members FROM assistant_notice_batches WHERE id=$1";
        let batch = self
            .store
            .read(move |sql| {
                sql::one(sql, query, &[id.into()])?
                    .map(|row| sql::json(&row))
                    .transpose()
            })
            .await?;
        let batch = batch.ok_or_else(|| ContractError::new(404, "Aviso inexistente"))?;
        let now = self.store.context.clock.now_ms();
        let connections = (self.enabled)("connections");
        let jira = connections && (self.enabled)("mcp");
        let work = (self.enabled)("agents");
        let members = match batch.get("members") {
            Some(JsValue::Array(members)) => members.clone(),
            _ => Vec::new(),
        };
        let ids: Vec<String> = members
            .iter()
            .filter_map(|member| string(member.get("id")))
            .collect();
        let day = members.first().and_then(|member| string(member.get("day")));
        let day = day.unwrap_or_default();
        let as_of = iso_string(now).unwrap_or_default();
        let (rows, deadlines) = {
            let ids = ids.clone();
            self.store
                .read(move |sql| {
                    let rows = attention_rows(sql, work, &day, &as_of, jira, Some(&ids))?;
                    let deadlines = match jira {
                        true => slack_deadlines(sql, &rows, &day, &as_of)?,
                        false => HashMap::new(),
                    };
                    Ok((rows, deadlines))
                })
                .await?
        };
        let agenda = self.agenda(now).await?;
        let by_id: HashMap<String, JsValue> = rows
            .iter()
            .filter(|row| {
                let kind = string(row.get("kind")).unwrap_or_default();
                connections || !["slack", "pr"].contains(&kind.as_str())
            })
            .map(|row| {
                let id = to_text(&field(row, "id"));
                let project = to_text(&field(row, "project_id"));
                let entry = entry_of(
                    row,
                    agenda.upcoming.get(&project),
                    now,
                    deadlines.get(&id).map(String::as_str),
                );
                (id, entry.value)
            })
            .collect();
        let entries = ids.iter().filter_map(|id| by_id.get(id).cloned());
        Ok(object([("entries", JsValue::Array(entries.collect()))]))
    }
}

/// The section of the daily brief by Gmail about the cases that reached the limit of notices. Empty
/// without any.
pub fn brief_email_reminders(
    sql: &Transaction<'_>,
    now: i64,
    connections: bool,
    mcp: bool,
) -> Result<String> {
    let (ticket, contract) = (recent_jira("$1", "c"), recent_contract("$1", "c"));
    let query = format!(
        "SELECT c.id,c.title,c.reason,c.kind,c.source,c.score,e.title AS project FROM assistant_cases c
    JOIN entities e ON e.id=c.project_id JOIN assistant_profiles p ON p.project_id=e.id
    WHERE {TRACKED} AND c.state='open' AND coalesce(c.source->>'dismissed',0)=0 AND ($2=1 OR c.kind NOT IN ('pr','slack','jira','contract'))
    AND (c.kind<>'jira' OR ($3=1 AND {ticket}))
    AND (c.kind<>'contract' OR ($3=1 AND {contract}))
    AND EXISTS(SELECT 1 FROM assistant_notice_days d WHERE d.item_id=c.id AND d.capped_at<=$1 AND d.capped_at>coalesce((
      SELECT max(sd.updated_at) FROM schedule_deliveries sd JOIN schedule_runs r ON r.id=sd.run_id
      JOIN schedules s ON s.id=r.schedule_id WHERE s.template='daily_brief' AND sd.target='gmail_self' AND sd.state='sent'),''))
    ORDER BY c.score DESC,c.title,c.id"
    );
    let now = iso_string(now).unwrap_or_default();
    let rows = sql.query(&query, &[now.into(), connections.into(), mcp.into()])?;
    if rows.is_empty() {
        return Ok(String::new());
    }
    let safe = |value: &JsValue, length: usize| {
        let line = one_line(&draft_text(value), length);
        let mut escaped = String::with_capacity(line.len());
        for c in line.chars() {
            if "\\*_[]<>`".contains(c) {
                escaped.push('\\');
            }
            escaped.push(c);
        }
        escaped
    };
    static LINK: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^https:\/\/[^\s<>()]+$", "i").ok());
    let mut lines = Vec::with_capacity(rows.len());
    for row in &rows {
        let row = sql::json(row)?;
        let url = Data::new(row.get("source")).string("url");
        let url = url.filter(|url| LINK.as_ref().is_some_and(|link| link.find(url).is_some()));
        let url = url.map_or_else(String::new, |url| format!(" · {url}"));
        lines.push(format!(
            "- {}/10 · {} · {} · {} — {}{url}",
            to_text(&field(&row, "score")),
            safe(&field(&row, "project"), 80),
            safe(&told(&source_label(&row)), 90),
            safe(&field(&row, "title"), 120),
            safe(&field(&row, "reason"), 240),
        ));
    }
    Ok(format!(
        "## Pendientes que alcanzaron el límite de avisos\n\n{}",
        lines.join("\n")
    ))
}
