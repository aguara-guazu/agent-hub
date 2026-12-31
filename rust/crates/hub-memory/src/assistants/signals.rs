//! What the tickets, the meetings and the pull requests of a project ask of the owner.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::process::Stdio;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::timezone;
use hub_js::{JsValue, iso_string, parse, parse_date};
use hub_store::Transaction;
use regress::Regex;
use serde_json::{Value, json};
use tokio::process::Command;
use url::Url;

use super::clock::local_clock;
use super::jira::{LiveIssue, assigned_to_owner, case_issue_key, issue_evidence};
use super::signal::{Kind, Signal, string, strings};
use super::slack::digest;
use super::trimmed;
use crate::cancel::Cancel;
use crate::connectors::calendar_window::occupies_calendar;
use crate::data::{Data, js, object, to_text, truthy};
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::projects::tasks::jira::map_status;
use crate::sql::{json as row_json, text};

const DAY_MS: i64 = 86_400_000;
const STALE_MS: i64 = 5 * DAY_MS;
const HOUR_MS: i64 = 3_600_000;
const GH_TIMEOUT: Duration = Duration::from_secs(25);
const GH_OUTPUT: usize = 4_000_000;
const PR_FIELDS: &str = "number,title,url,author,updatedAt,headRefName,headRefOid,reviewRequests,reviewDecision,statusCheckRollup,isDraft";

fn matches(source: &str, text: &str) -> bool {
    Regex::with_flags(source, "i").is_ok_and(|p| p.find(text).is_some())
}

struct Task<'a> {
    live: &'a LiveIssue,
    id: Option<String>,
    state: &'static str,
    owned: bool,
    case_key: String,
}

impl Task<'_> {
    fn done(&self) -> bool {
        matches!(self.state, "done" | "dropped")
    }
}

/// Task ids and case keys already known for the tickets, by `site/KEY`.
fn known(sql: &Transaction<'_>, project: &str) -> Result<[HashMap<String, String>; 2]> {
    let query =
        "SELECT external_key,external_site,id FROM tasks WHERE project_id=$1 AND kind='jira'";
    let tasks = sql
        .query(query, &[project.into()])?
        .iter()
        .map(|row| {
            let key = format!(
                "{}/{}",
                text(row, "external_site"),
                text(row, "external_key")
            );
            (key, text(row, "id"))
        })
        .collect();
    let query = "SELECT kind,title,source,source_key FROM assistant_cases WHERE project_id=$1 AND kind='jira'";
    let mut cases = HashMap::new();
    for row in sql.query(query, &[project.into()])? {
        let row = row_json(&row)?;
        let source = Data::new(row.get("source"));
        // Older local-only cases may lack a Jira URL.
        let site = source
            .string("url")
            .and_then(|url| Url::parse(&url).ok())
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_default();
        let key = case_issue_key(&row).unwrap_or_else(|| "undefined".to_owned());
        let saved = row.get("source_key").map(to_text).unwrap_or_default();
        cases.insert(format!("{site}/{key}"), saved);
    }
    Ok([tasks, cases])
}

#[derive(Default)]
struct Links {
    dependents: HashMap<String, BTreeSet<String>>,
    prerequisites: HashMap<String, BTreeSet<String>>,
}

impl Links {
    fn blocks(&mut self, key: &str, dependent: &str) {
        let dependents = self.dependents.entry(key.to_owned()).or_default();
        dependents.insert(dependent.to_owned());
        let upstream = self.prerequisites.entry(dependent.to_owned()).or_default();
        upstream.insert(key.to_owned());
    }
}

fn links(tasks: &[Task<'_>]) -> Links {
    let keys = |wanted: &dyn Fn(&Task<'_>) -> bool| -> HashSet<&str> {
        let tasks = tasks.iter().filter(|t| wanted(t));
        tasks.map(|t| t.live.issue.key.as_str()).collect()
    };
    let mine = keys(&|t| t.owned && !t.done());
    let closed = keys(&|t| t.done());
    let mut found = Links::default();
    for task in tasks {
        let own = task.live.issue.key.as_str();
        if closed.contains(own) {
            continue;
        }
        for link in &task.live.issue.links {
            let outward = link.get("outwardIssue").filter(|v| **v != JsValue::Null);
            let inward = link.get("inwardIssue").filter(|v| **v != JsValue::Null);
            let Some(linked) = outward.or(inward) else {
                continue;
            };
            let Some(key) = linked.get("key").filter(|k| truthy(Some(k))).map(to_text) else {
                continue;
            };
            let category = linked
                .get("fields")
                .and_then(|f| f.get("status"))
                .and_then(|s| s.get("statusCategory"))
                .and_then(|c| c.get("key"))
                .map(to_text);
            if closed.contains(key.as_str()) || category.as_deref() == Some("done") {
                continue;
            }
            let side = if truthy(link.get("outwardIssue")) {
                "outward"
            } else {
                "inward"
            };
            let verb = link.get("type").and_then(|t| t.get(side));
            let verb = verb.map_or_else(|| "undefined".to_owned(), to_text);
            let verb = trimmed(&verb);
            if matches("^(blocks|bloquea)$", verb) && mine.contains(key.as_str()) {
                found.blocks(own, &key);
            }
            if matches(
                "^(is blocked by|es bloquead[oa] por|está bloquead[oa] por)$",
                verb,
            ) && task.owned
            {
                found.blocks(&key, own);
            }
        }
    }
    found
}

fn optional(value: Option<&str>) -> JsValue {
    value.map_or(JsValue::Null, string)
}

fn ticket(
    task: &Task<'_>,
    links: &Links,
    today: &str,
    now: i64,
    mine_only: bool,
) -> Option<Signal> {
    if task.done() || (mine_only && !task.owned) {
        return None;
    }
    let issue = &task.live.issue;
    let due: String = issue
        .due_at
        .as_deref()
        .unwrap_or_default()
        .chars()
        .take(10)
        .collect();
    let late = !due.is_empty() && due.as_str() < today;
    let priority = trimmed(issue.priority.as_deref().unwrap_or_default()).to_owned();
    let weight = if matches(
        "^(highest|critical|blocker|cr[ií]tica?|m[aá]xima)$",
        &priority,
    ) {
        3
    } else if matches("^(high|alta)$", &priority) {
        2
    } else {
        0
    };
    let updated = issue.updated.as_deref().filter(|u| !u.is_empty());
    let stale = updated
        .and_then(parse_date)
        .is_some_and(|at| now - at >= STALE_MS);
    let listed = |links: &HashMap<String, BTreeSet<String>>| -> Vec<String> {
        links
            .get(&issue.key)
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    };
    let downstream = listed(&links.dependents);
    let upstream = listed(&links.prerequisites);
    let mut reasons: Vec<String> = [
        late.then(|| format!("Venció el {due}")),
        (due == today).then(|| "Vence hoy".to_owned()),
        (weight > 0).then(|| format!("Jira indica prioridad {priority}")),
        (task.state == "blocked").then(|| "Figura bloqueada en Jira".to_owned()),
        stale.then(|| "Lleva al menos cinco días sin actualización".to_owned()),
        (!downstream.is_empty()).then(|| format!("Bloquea tus tareas {}", downstream.join(", "))),
        (!upstream.is_empty()).then(|| {
            let keys = upstream.join(", ");
            format!("Jira marca como dependencias de tu tarea {keys}")
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    if reasons.is_empty() {
        return None;
    }
    if task.owned {
        reasons.push("Está asignada a vos".to_owned());
    }
    let title = format!("{} · {}", issue.key, issue.summary);
    let evidence = issue_evidence(task.live);
    let url = evidence.get("url").map(to_text).unwrap_or_default();
    let score = 3
        + i32::from(task.owned) * 2
        + if late { 2 } else { i32::from(due == today) }
        + weight
        + i32::from(task.state == "blocked")
        + if downstream.is_empty() { 0 } else { 3 };
    let description = issue.description.clone().unwrap_or_default();
    let mut lines = vec![title.clone(), description];
    lines.extend(reasons.iter().cloned());
    let at = match &issue.updated {
        Some(updated) => updated.clone(),
        None => iso_string(now).unwrap_or_default(),
    };
    let fingerprint = digest(&JsValue::Array(vec![evidence.clone(), strings(&reasons)]));
    let scope_key = issue.key.split('-').next().unwrap_or_default();
    let source = object([
        ("url", string(&url)),
        ("task_id", optional(task.id.as_deref())),
        ("jira_verification", string("verified")),
        ("jira_scope_key", string(scope_key)),
        ("jira_scope_site", optional(issue.site.as_deref())),
        ("status", string(task.state)),
        ("issue_key", string(&issue.key)),
        ("due_at", optional(issue.due_at.as_deref())),
        ("priority", string(&priority)),
        ("downstream", strings(&downstream)),
        ("assignee", optional(issue.assignee.as_deref())),
        (
            "assignee_account_id",
            optional(issue.assignee_account_id.as_deref()),
        ),
        ("owned", JsValue::Bool(task.owned)),
    ]);
    Some(Signal {
        key: task.case_key.clone(),
        kind: Kind::Jira,
        title,
        text: lines.join("\n"),
        at,
        url,
        score: f64::from(score.min(10)),
        reasons,
        fingerprint,
        source: Data::new(Some(&source)),
        evidence: Some(vec![evidence]),
    })
}

/// `es-AR` date and time of an instant in a zone, as `d/m/yyyy, hh:mm:ss`.
/// The hour runs from 01 to 12 and carries no day period, as ICU spells this locale.
fn spoken_time(at: i64, zone: &str) -> Option<String> {
    let text = iso_string(at.checked_add(timezone::offset_millis(zone, at)?)?)?;
    let number = |part: &str| part.parse::<u32>().ok();
    let (day, month) = (number(text.get(8..10)?)?, number(text.get(5..7)?)?);
    let hour = (number(text.get(11..13)?)? + 11) % 12 + 1;
    Some(format!(
        "{day}/{month}/{}, {hour:02}{}",
        text.get(..4)?,
        text.get(13..19)?
    ))
}

fn meetings(
    sql: &Transaction<'_>,
    project: &str,
    profile: &Value,
    now: i64,
) -> Result<Vec<Signal>> {
    let query = "SELECT e.id,e.title,e.data,e.updated_at,s.url FROM entities e JOIN links l ON l.from_id=e.id AND l.type='project'
    JOIN sources s ON s.entity_id=e.id AND s.status='active' WHERE e.kind='event' AND l.to_id=$1 AND COALESCE(e.data->>'status','')<>'cancelled'
    AND julianday(e.data->>'occurred_at') BETWEEN julianday($2) AND julianday($3) ORDER BY e.data->>'occurred_at'";
    let time = |at: i64| hub_store::Param::from(iso_string(at).unwrap_or_default());
    let mut signals = Vec::new();
    for row in sql.query(query, &[project.into(), time(now), time(now + DAY_MS)])? {
        let row = row_json(&row)?;
        let mut event = Data::new(row.get("data"));
        let start = event.get("scheduled_start").cloned();
        let at = event.get("occurred_at").map(to_text).unwrap_or_default();
        match start {
            Some(start) => event.put("start".into(), start),
            None => drop(event.remove("start")),
        }
        if !occupies_calendar(event.value()) {
            continue;
        }
        let (Some(instant), id) = (parse_date(&at), row.get("id").map(to_text)) else {
            continue;
        };
        let id = id.unwrap_or_default();
        let url = row.get("url").filter(|u| truthy(Some(u))).map(to_text);
        let url = url.unwrap_or_else(|| format!("/#/memory/entities/{id}"));
        let soon = instant - now < HOUR_MS;
        let zone = profile["timezone"].as_str().unwrap_or_default();
        let spoken = spoken_time(instant, zone).ok_or_else(ContractError::internal)?;
        let title = row.get("title").map(to_text).unwrap_or_default();
        let part = row.get("updated_at").cloned().unwrap_or(JsValue::Null);
        let day = local_clock(profile, instant).ok_or_else(ContractError::internal)?;
        let source = json!({ "url": url, "event_id": id, "calendar_day": day.date });
        signals.push(Signal {
            key: format!("meeting/{id}"),
            kind: Kind::Meeting,
            title: title.clone(),
            text: title,
            at,
            url,
            score: if soon { 8.0 } else { 5.0 },
            reasons: vec![format!("Reunión del proyecto prevista para {spoken}")],
            fingerprint: digest(&JsValue::Array(vec![part, JsValue::Bool(soon)])),
            source: Data::new(Some(&js(source))),
            evidence: None,
        });
    }
    Ok(signals)
}

/// The mirror only contributes stable links to existing cases: every field used to judge a ticket
/// comes from `issues`, this read of Jira. `profile` is a parsed profile.
pub fn project_signals(
    sql: &Transaction<'_>,
    project: &str,
    profile: &Value,
    now: i64,
    issues: &[LiveIssue],
) -> Result<Vec<Signal>> {
    let today = local_clock(profile, now).ok_or_else(ContractError::internal)?;
    let [ids, cases] = match issues.is_empty() {
        true => Default::default(),
        false => known(sql, project)?,
    };
    let tasks: Vec<Task<'_>> = issues
        .iter()
        .map(|live| {
            let issue = &live.issue;
            let site = issue.site.as_deref().unwrap_or("null");
            let (own, loose) = (format!("{site}/{}", issue.key), format!("/{}", issue.key));
            let id = ids.get(&own).or_else(|| ids.get(&loose)).cloned();
            let case_key = cases.get(&own).or_else(|| cases.get(&loose)).cloned();
            let case_key =
                case_key.unwrap_or_else(|| format!("jira/{}", id.as_deref().unwrap_or(&own)));
            Task {
                live,
                id,
                state: map_status(&issue.status, issue.category.as_deref()),
                owned: assigned_to_owner(profile, live),
                case_key,
            }
        })
        .collect();
    let links = links(&tasks);
    let mine_only = profile["jira_assignee_scope"] == "mine";
    let mut signals: Vec<Signal> = tasks
        .iter()
        .filter_map(|task| ticket(task, &links, &today.date, now, mine_only))
        .collect();
    signals.extend(meetings(sql, project, profile, now)?);
    Ok(signals)
}

/// The GitHub CLI signed in on this machine.
pub trait Gh: Send + Sync {
    fn run<'a>(&'a self, args: &'a [&'a str]) -> Reply<'a, String, Error>;
}

pub struct InstalledGh;

impl Gh for InstalledGh {
    fn run<'a>(&'a self, args: &'a [&'a str]) -> Reply<'a, String, Error> {
        Box::pin(async move {
            let failed = |detail: String| Error::from(ContractError::new(500, detail));
            let mut command = Command::new("gh");
            command
                .args(args)
                .env("GH_PROMPT_DISABLED", "1")
                .stdin(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            command.creation_flags(0x0800_0000);
            let output = tokio::time::timeout(GH_TIMEOUT, command.output()).await;
            let asked = format!("Command failed: gh {}", args.join(" "));
            let output = output
                .map_err(|_| failed(asked.clone()))?
                .map_err(|error| failed(format!("spawn gh {error}")))?;
            if !output.status.success() {
                let said = String::from_utf8_lossy(&output.stderr);
                return Err(failed(format!("{asked}\n{said}")));
            }
            if output.stdout.len() > GH_OUTPUT {
                return Err(failed("stdout maxBuffer length exceeded".to_owned()));
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        })
    }
}

/// The open pull requests of a repository that wait for the owner.
pub async fn pull_requests(repo: &str, gh: &dyn Gh, cancel: &Cancel) -> Result<Vec<Signal>> {
    let aborted = || Error::from(ContractError::new(500, "The operation was aborted"));
    let run = async |args: &[&str]| -> Result<String> {
        cancel.or(gh.run(args)).await.ok_or_else(aborted)?
    };
    let login = run(&["api", "user", "--jq", ".login"]).await?;
    let login = trimmed(&login).to_lowercase();
    let listing = |filter: [&'static str; 2]| {
        let mut args = vec!["pr", "list", "--repo", repo, "--state", "open"];
        args.extend(filter);
        args.extend(["--limit", "500", "--json", PR_FIELDS]);
        args
    };
    let (own, review) = (
        listing(["--author", "@me"]),
        listing(["--search", "review-requested:@me"]),
    );
    let (own, review) = tokio::join!(run(&own), run(&review));
    let mut rows: Vec<(String, JsValue)> = Vec::new();
    for listed in [own?, review?] {
        let listed = parse(&listed).map_err(|error| ContractError::new(500, error.to_string()))?;
        let JsValue::Array(listed) = listed else {
            continue;
        };
        for row in listed {
            let number = row.get("number").map(to_text).unwrap_or_default();
            match rows.iter_mut().find(|(known, _)| *known == number) {
                Some((_, known)) => *known = row,
                None => rows.push((number, row)),
            }
        }
    }
    Ok(rows
        .iter()
        .filter_map(|(number, row)| pull_request(repo, &login, number, row))
        .collect())
}

fn pull_request(repo: &str, login: &str, number: &str, row: &JsValue) -> Option<Signal> {
    let part = |key: &str| row.get(key).map(to_text).unwrap_or_default();
    let list = |key: &str| match row.get(key) {
        Some(JsValue::Array(items)) => items.as_slice(),
        _ => &[],
    };
    let named = |value: Option<&JsValue>| {
        let name = value.and_then(|v| crate::data::string(v.get("login")));
        name.is_some_and(|name| name.to_lowercase() == login)
    };
    let reviewer = list("reviewRequests").iter().any(|r| named(Some(r)));
    let author = named(row.get("author"));
    let failed = list("statusCheckRollup").iter().any(|check| {
        let said = |key: &str| check.get(key).filter(|v| truthy(Some(v))).map(to_text);
        let outcome = said("conclusion")
            .or_else(|| said("state"))
            .unwrap_or_default();
        ["FAILURE", "ERROR", "TIMED_OUT", "ACTION_REQUIRED"].contains(&outcome.as_str())
    });
    let changes = part("reviewDecision") == "CHANGES_REQUESTED";
    if !(reviewer && !truthy(row.get("isDraft"))) && !(author && (changes || failed)) {
        return None;
    }
    let reasons: Vec<String> = [
        (reviewer, "Te pidieron una revisión"),
        (author && failed, "Fallaron los checks de tu PR"),
        (author && changes, "Solicitaron cambios en tu PR"),
    ]
    .into_iter()
    .filter(|(holds, _)| *holds)
    .map(|(_, reason)| reason.to_owned())
    .collect();
    let url = part("url");
    let sha = row.get("headRefOid").cloned().unwrap_or(JsValue::Null);
    let source = object([
        ("url", string(&url)),
        ("repo", string(repo)),
        ("sha", sha.clone()),
        (
            "number",
            row.get("number").cloned().unwrap_or(JsValue::Null),
        ),
    ]);
    Some(Signal {
        key: format!("pr/{repo}/{number}"),
        kind: Kind::Pr,
        title: format!("{repo}#{number} · {}", part("title")),
        text: format!("{} {}", part("title"), part("headRefName")),
        at: part("updatedAt"),
        url,
        score: if author && failed { 8.0 } else { 6.0 },
        fingerprint: digest(&JsValue::Array(vec![sha, strings(&reasons)])),
        reasons,
        source: Data::new(Some(&source)),
        evidence: None,
    })
}
