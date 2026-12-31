//! The contracts of the projects: their verified copy in the memory and what they add to signals.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use hub_contracts::assistants::{PROJECT_CONTRACTS, notion_id};
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::{Param, Transaction};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use super::cases::recent_jira;
use super::jira::{LiveIssue, assigned_to_owner, issue_evidence};
use super::notion_reader::{ContractRow, NotionRead, read_notion_contracts};
use super::portfolio::read_policy;
use super::signal::{Kind, Signal, string};
use super::slack::digest;
use super::{spaced, unaccented};
use crate::cancel::{Cancel, CancelHandle};
use crate::connectors::calendar_window::occupies_calendar;
use crate::data::{Data, head, js, object, to_text, truthy};
use crate::error::Result;
use crate::projects::tasks::jira::map_status;
use crate::sql::{json as row_json, one, write};
use crate::store::Store;

const MINUTE: i64 = 60_000;
const DAY: f64 = 86_400_000.0;
const MOST_COMPLETED: usize = 5;
const UNCONNECTED: &str = "Conectá Notion en Servidores MCP para verificar los contratos";

fn normalize(text: &str) -> String {
    spaced(&unaccented(text).to_lowercase())
}

fn field<'a>(contract: &'a Value, name: &str) -> Option<&'a str> {
    contract[name].as_str().filter(|value| !value.is_empty())
}

fn contract_end(contract: &Value) -> Option<&str> {
    ["closed", "extension", "end"]
        .into_iter()
        .find_map(|name| contract[name].as_str())
        .filter(|date| !date.is_empty())
}

fn days(from: &str, to: &str) -> Option<f64> {
    Some((parse_date(to)? - parse_date(from)?) as f64 / DAY)
}

fn areas(contract: &Value) -> String {
    let names = contract["areas"].as_array().into_iter().flatten();
    names
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

struct Project {
    id: String,
    binding: Option<String>,
    title: String,
    aliases: Vec<String>,
    company: Option<String>,
}

/// The active projects, and the text that changes when any of what identifies them does.
fn tracked_projects(sql: &Transaction<'_>) -> Result<(Vec<Project>, String)> {
    let query = "SELECT e.id,e.title,p.config->>'notion_project' AS binding,coalesce(e.data->'aliases','[]') AS aliases,
    (SELECT c.title FROM links l JOIN entities c ON c.id=l.to_id AND c.kind='company' WHERE l.from_id=e.id AND l.type='company' LIMIT 1) AS company
    FROM entities e JOIN assistant_profiles p ON p.project_id=e.id WHERE e.kind='project' AND p.config->>'active'=1
    AND e.data->>'memory_state' IS NOT 'archived' AND e.data->>'merged_into' IS NULL AND e.id NOT IN(SELECT project_id FROM archived_projects) ORDER BY e.id";
    let (mut projects, mut seen) = (Vec::new(), String::new());
    for row in sql.query(query, &[])? {
        let row = row_json(&row)?;
        seen.push_str(&hub_js::stringify(&row));
        let part = |name: &str| row.get(name).filter(|v| truthy(Some(v))).map(to_text);
        let aliases = part("aliases").and_then(|text| serde_json::from_str::<Value>(&text).ok());
        projects.push(Project {
            id: part("id").unwrap_or_default(),
            binding: part("binding"),
            title: part("title").unwrap_or_default(),
            aliases: aliases
                .as_ref()
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            company: part("company"),
        });
    }
    Ok((projects, seen))
}

/// The contracts of each project, matched by binding, then by name or alias, then by company.
fn assignments(projects: &[Project], rows: &[ContractRow]) -> HashMap<String, Vec<Value>> {
    let mut identities: HashMap<String, HashSet<&str>> = HashMap::new();
    for reference in rows.iter().flat_map(|row| &row.projects) {
        if let Some(id) = reference
            .id
            .as_deref()
            .filter(|_| !reference.name.is_empty())
        {
            identities
                .entry(normalize(&reference.name))
                .or_default()
                .insert(id);
        }
    }
    let mut result: HashMap<String, Vec<Value>> = HashMap::new();
    for row in rows {
        let mut matched: Vec<&str> = Vec::new();
        for reference in &row.projects {
            let mut matches: Vec<&Project> = projects
                .iter()
                .filter(|p| {
                    let bound = p.binding.as_deref().and_then(notion_id);
                    reference.id.is_some() && p.binding.is_some() && bound == reference.id
                })
                .collect();
            if matches.is_empty() {
                let name = normalize(&reference.name);
                if name.is_empty() || identities.get(&name).is_some_and(|ids| ids.len() > 1) {
                    continue;
                }
                let eligible = || projects.iter().filter(|p| p.binding.is_none());
                matches = eligible()
                    .filter(|p| {
                        std::iter::once(&p.title)
                            .chain(&p.aliases)
                            .any(|v| normalize(v) == name)
                    })
                    .collect();
                if matches.is_empty() {
                    matches = eligible()
                        .filter(|p| p.company.as_deref().is_some_and(|c| normalize(c) == name))
                        .collect();
                }
            }
            if let [only] = matches.as_slice()
                && !matched.contains(&only.id.as_str())
            {
                matched.push(&only.id);
            }
        }
        for id in matched {
            result
                .entry(id.to_owned())
                .or_default()
                .push(row.contract.clone());
        }
    }
    result
}

pub fn contract_evidence(contract: &Value, remote: bool) -> JsValue {
    let dates = [
        ("Inicio", "start"),
        ("Fin previsto", "end"),
        ("Prórroga hasta", "extension"),
        ("Cierre registrado", "closed"),
    ];
    let mut text = vec![format!("Contrato de {}", areas(contract))];
    text.extend(
        dates
            .iter()
            .filter_map(|(label, name)| Some(format!("{label} {}", field(contract, name)?))),
    );
    let part = |name: &str| contract[name].as_str().unwrap_or_default();
    let at = contract["start"]
        .as_str()
        .or_else(|| contract["end"].as_str());
    object([
        ("id", string(&format!("notion/{}", part("id")))),
        ("title", string(part("title"))),
        ("url", string(part("url"))),
        ("at", string(at.unwrap_or_default())),
        ("text", string(&text.join(" · "))),
        ("remote", JsValue::Bool(remote)),
    ])
}

/// `items` are stored `ProjectContract`s; `today` is a calendar day.
pub fn contract_signals(items: &[Value], today: &str, remote: bool) -> Vec<Signal> {
    let mut result = Vec::new();
    for contract in items {
        let end = contract_end(contract);
        for milestone in ["start", "end"] {
            let starts = milestone == "start";
            let date = if starts {
                field(contract, "start")
            } else {
                end
            };
            let Some(date) = date else { continue };
            if field(contract, "closed").is_some_and(|closed| closed <= today) {
                continue;
            }
            let Some(delta) = days(today, date) else {
                continue;
            };
            let (first, last) = if starts { (0.0, 7.0) } else { (-7.0, 14.0) };
            if delta < first || delta > last {
                continue;
            }
            let stage = if delta < 0.0 {
                "past"
            } else if delta == 0.0 {
                "today"
            } else if delta <= 3.0 {
                "near"
            } else {
                "upcoming"
            };
            let label = if starts {
                "Inicio contractual"
            } else {
                "Fin contractual previsto"
            };
            let reason = if !starts && delta < 0.0 {
                "Pasó la fecha prevista y Notion aún no registra un cierre"
            } else {
                label
            };
            let evidence = contract_evidence(contract, remote);
            let part = |name: &str| contract[name].as_str().unwrap_or_default();
            let source = json!({ "url": part("url"), "contract_id": part("id"), "due_at": date, "remote": remote });
            result.push(Signal {
                key: format!("contract/{}/{milestone}", part("id")),
                kind: Kind::Contract,
                title: format!("{label} · {}", part("title")),
                at: date.to_owned(),
                url: part("url").to_owned(),
                text: evidence.get("text").map(to_text).unwrap_or_default(),
                score: if delta <= 3.0 { 8.0 } else { 6.0 },
                reasons: vec![format!("{reason} · {date}")],
                evidence: Some(vec![evidence]),
                fingerprint: digest(&JsValue::Array(vec![
                    js(contract.clone()),
                    string(milestone),
                    string(stage),
                ])),
                source: Data::new(Some(&js(source))),
            });
        }
    }
    result
}

/// Adds the contractual window that applies to a ticket or a meeting. Overlapping scopes can both
/// supply evidence.
pub fn with_contract_context(
    mut signal: Signal,
    items: &[Value],
    today: &str,
    remote: bool,
) -> Signal {
    if items.is_empty() || !matches!(signal.kind, Kind::Jira | Kind::Meeting) {
        return signal;
    }
    let meeting = signal.kind == Kind::Meeting;
    let dated = if meeting { "calendar_day" } else { "due_at" };
    let due = signal.source.truthy("due_at");
    let date = signal
        .source
        .some(dated)
        .map(|value| head(&to_text(value), 10).to_string_lossy())
        .filter(|date| !date.is_empty())
        .unwrap_or_else(|| today.to_owned());
    let date = date.as_str();
    let covering: Vec<&Value> = items
        .iter()
        .filter(|c| {
            field(c, "start").is_none_or(|start| start <= date)
                && contract_end(c).is_none_or(|end| end >= date)
        })
        .collect();
    let distance = |contract: &Value| {
        [field(contract, "start"), contract_end(contract)]
            .into_iter()
            .flatten()
            .filter_map(|d| days(date, d).map(f64::abs))
            .fold(f64::INFINITY, f64::min)
    };
    let chosen = if covering.is_empty() {
        let mut nearest: Vec<&Value> = items.iter().collect();
        nearest.sort_by(|a, b| distance(a).total_cmp(&distance(b)));
        nearest.truncate(1);
        nearest
    } else {
        covering.clone()
    };
    let extra: Vec<JsValue> = chosen
        .iter()
        .map(|c| contract_evidence(c, remote))
        .collect();
    for contract in &chosen {
        let (end, start) = (contract_end(contract), field(contract, "start"));
        if let Some(end) = end.filter(|end| date > *end) {
            let what = if meeting {
                "La reunión"
            } else if due {
                "El vencimiento de Jira"
            } else {
                "La tarea sigue abierta"
            };
            signal.reasons.push(format!(
                "{what} queda después del fin del contrato de {} ({end})",
                areas(contract)
            ));
        } else if let Some(start) = start.filter(|start| date < *start) {
            signal.reasons.push(format!(
                "La actividad está prevista antes del inicio contractual del {start}"
            ));
        } else if let Some(end) = end {
            let kind = if field(contract, "closed").is_some() {
                "cierre registrado "
            } else {
                "fin prevista "
            };
            signal.reasons.push(format!(
                "El contrato de {} tiene fecha de {kind}{end}",
                areas(contract)
            ));
        }
    }
    signal.score = (signal.score + f64::from(u8::from(covering.is_empty()))).min(10.0);
    for evidence in &extra {
        signal.text.push('\n');
        signal
            .text
            .push_str(&evidence.get("text").map(to_text).unwrap_or_default());
    }
    signal.fingerprint = digest(&JsValue::Array(vec![
        string(&signal.fingerprint),
        JsValue::Array(extra.clone()),
        super::signal::strings(&signal.reasons),
    ]));
    signal.evidence.get_or_insert_default().extend(extra);
    signal
}

/// The verified contracts of a project, while they are less than an hour old.
pub struct Verified {
    pub items: Vec<Value>,
    pub remote: bool,
}

#[derive(Clone)]
struct Attempt {
    key: String,
    at: i64,
    error: String,
}

/// A refresh shared by whoever asks while it runs.
type Refresh = Arc<OnceCell<std::result::Result<String, String>>>;

struct State {
    completed: HashMap<String, (i64, Vec<JsValue>)>,
    last: Option<Attempt>,
    pending: Option<Refresh>,
    abort: (CancelHandle, Cancel),
}

pub struct ContractTracker {
    store: Store,
    read: Option<Arc<dyn NotionRead>>,
    enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    state: Mutex<State>,
}

impl ContractTracker {
    pub fn new(
        store: Store,
        read: Option<Arc<dyn NotionRead>>,
        enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            read,
            enabled,
            state: Mutex::new(State {
                completed: HashMap::new(),
                last: None,
                pending: None,
                abort: Cancel::pair(),
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> i64 {
        self.store.context.clock.now_ms()
    }

    pub fn enabled(&self) -> bool {
        (self.enabled)()
    }

    pub fn invalidate(&self) {
        let mut state = self.state();
        state.abort.0.cancel();
        state.abort = Cancel::pair();
        state.last = None;
        state.pending = None;
        state.completed.clear();
    }

    pub fn clear_progress(&self, project: &str) {
        self.state().completed.remove(project);
    }

    /// Keeps the last tickets the owner finished. `profile` is a parsed profile.
    pub fn record_progress(&self, project: &str, profile: &Value, issues: Option<&[LiveIssue]>) {
        self.clear_progress(project);
        let Some(issues) = issues else { return };
        let everyone = profile["jira_assignee_scope"] == "project";
        let mut completed: Vec<&LiveIssue> = issues
            .iter()
            .filter(|i| {
                (everyone || assigned_to_owner(profile, i))
                    && map_status(&i.issue.status, i.issue.category.as_deref()) == "done"
            })
            .collect();
        completed.sort_by(|a, b| {
            let updated = |i: &LiveIssue| i.issue.updated.clone().unwrap_or_default();
            updated(b).cmp(&updated(a))
        });
        let evidence = completed.into_iter().take(MOST_COMPLETED);
        let evidence = evidence.map(issue_evidence).collect();
        let now = self.now();
        self.state()
            .completed
            .insert(project.to_owned(), (now, evidence));
    }

    /// Why the contracts could not be verified, or nothing.
    pub async fn refresh(&self, force: bool) -> Result<String> {
        if !(self.enabled)() {
            return Ok(String::new());
        }
        let (pending, cancel) = {
            let mut state = self.state();
            let pending = state.pending.get_or_insert_default().clone();
            (pending, state.abort.1.clone())
        };
        let outcome = pending
            .get_or_init(|| async { self.sync(force, &cancel).await.map_err(|e| e.to_string()) })
            .await
            .clone();
        let mut state = self.state();
        if state
            .pending
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(p, &pending))
        {
            state.pending = None;
        }
        outcome.map_err(|message| hub_contracts::ContractError::new(500, message).into())
    }

    async fn sync(&self, force: bool, cancel: &Cancel) -> Result<String> {
        let db = &self.store.context.db;
        let (settings, projects, seen) = write(db, |sql| {
            let settings = read_policy(sql)?.config["notion_contracts"].clone();
            let (projects, seen) = tracked_projects(sql)?;
            Ok((settings, projects, seen))
        })
        .await?;
        let chosen = settings["areas"].as_array().is_some_and(|a| !a.is_empty());
        if !chosen || !truthy(Some(&js(settings["database"].clone()))) || projects.is_empty() {
            return Ok(String::new());
        }
        let key = digest(&JsValue::Array(vec![js(settings.clone()), string(&seen)]));
        let now = self.now();
        if !force
            && let Some(last) = self.state().last.clone()
            && last.key == key
            && now - last.at < if last.error.is_empty() { 15 } else { 2 } * MINUTE
        {
            return Ok(last.error);
        }
        let read = match &self.read {
            Some(read) => read_notion_contracts(read.as_ref(), &settings, cancel)
                .await
                .map_err(|e| head(&e.to_string(), 300).to_string_lossy()),
            None => Err(UNCONNECTED.to_owned()),
        };
        let error = read.as_ref().err().cloned().unwrap_or_default();
        if cancel.is_cancelled() || !(self.enabled)() {
            return Ok(String::new());
        }
        let found = read.ok().map(|rows| assignments(&projects, &rows));
        let (enabled, halted, expected) = (self.enabled.clone(), cancel.clone(), key.clone());
        let saved = write(db, move |sql| {
            if halted.is_cancelled() || !enabled() {
                return Ok(false);
            }
            let settings = read_policy(sql)?.config["notion_contracts"].clone();
            let (_, seen) = tracked_projects(sql)?;
            if digest(&JsValue::Array(vec![js(settings), string(&seen)])) != expected {
                return Ok(false);
            }
            for project in &projects {
                save(sql, &project.id, found.as_ref(), now)?;
            }
            Ok(true)
        })
        .await?;
        if saved && !cancel.is_cancelled() {
            self.state().last = Some(Attempt {
                key,
                at: now,
                error: error.clone(),
            });
        }
        Ok(error)
    }

    pub async fn project(&self, id: &str) -> Result<Verified> {
        if !(self.enabled)() {
            return Ok(Verified {
                items: Vec::new(),
                remote: false,
            });
        }
        let id = id.to_owned();
        let row = write(&self.store.context.db, move |sql| {
            let query = "SELECT data->'notion_contracts' AS contracts, data->>'remote_processing' AS permission FROM entities WHERE id=$1";
            one(sql, query, &[id.into()])?.map(|row| row_json(&row)).transpose()
        })
        .await?;
        let part = |name: &str| row.as_ref().and_then(|row| row.get(name));
        let stored = part("contracts")
            .filter(|v| truthy(Some(v)))
            .and_then(|v| serde_json::from_str::<Value>(&to_text(v)).ok());
        let snapshot = PROJECT_CONTRACTS.parse(stored.as_ref()).ok();
        let now = self.now();
        let fresh = snapshot.filter(|s| {
            s["status"] == "verified"
                && s["verified_at"]
                    .as_str()
                    .and_then(parse_date)
                    .is_some_and(|at| now - at <= 60 * MINUTE)
        });
        let items = fresh.and_then(|s| s["items"].as_array().cloned());
        let remote = match part("permission") {
            Some(JsValue::Bool(false)) => false,
            Some(JsValue::Number(n)) => *n != 0.0,
            Some(JsValue::String(s)) => s.to_string_lossy() != "false",
            _ => true,
        };
        Ok(Verified {
            items: items.unwrap_or_default(),
            remote,
        })
    }

    pub async fn evidence(&self, project: &str) -> Result<Vec<JsValue>> {
        self.refresh(false).await?;
        let Verified { items, remote } = self.project(project).await?;
        Ok(items.iter().map(|c| contract_evidence(c, remote)).collect())
    }

    /// What was finished, what is coming in the calendar and the open tickets of a project.
    pub async fn activities(&self, project: &str) -> Result<Vec<JsValue>> {
        if !(self.enabled)() {
            return Ok(Vec::new());
        }
        let now = self.now();
        let mut result = match self.state().completed.get(project) {
            Some((at, evidence)) if now - at < 15 * MINUTE => evidence.clone(),
            _ => Vec::new(),
        };
        let iso = iso_string(now).unwrap_or_default();
        let project = project.to_owned();
        let found = write(&self.store.context.db, move |sql| {
            let params: [Param; 2] = [project.into(), iso.into()];
            let mut found = meetings(sql, &params)?;
            found.extend(open_tickets(sql, &params)?);
            Ok(found)
        })
        .await?;
        result.extend(found);
        Ok(result)
    }
}

fn save(
    sql: &Transaction<'_>,
    project: &str,
    found: Option<&HashMap<String, Vec<Value>>>,
    now: i64,
) -> Result<()> {
    let Some(found) = found else {
        sql.query(
            "UPDATE entities SET data=json_set(data,'$.notion_contracts.status','unavailable') WHERE id=$1 AND data->>'$.notion_contracts.status'='verified'",
            &[project.into()],
        )?;
        return Ok(());
    };
    let mut items = found.get(project).cloned().unwrap_or_default();
    items.sort_by(|a, b| {
        let key = |c: &Value| {
            let part = |name: &str| c[name].as_str().unwrap_or_default().to_owned();
            (part("start"), part("id"))
        };
        key(a).cmp(&key(b))
    });
    if items.is_empty() {
        sql.query(
            "UPDATE entities SET data=json_remove(data,'$.notion_contracts') WHERE id=$1 AND json_type(data,'$.notion_contracts') IS NOT NULL",
            &[project.into()],
        )?;
    } else {
        let contracts =
            json!({ "items": items, "verified_at": iso_string(now), "status": "verified" });
        sql.query(
            "UPDATE entities SET data=json_set(data,'$.notion_contracts',json($2)) WHERE id=$1",
            &[project.into(), Param::Json(js(contracts))],
        )?;
    }
    Ok(())
}

/// The events of the next two weeks that take the time of the person. `params` are project and now.
fn meetings(sql: &Transaction<'_>, params: &[Param]) -> Result<Vec<JsValue>> {
    let query = "SELECT e.id,e.title,e.data,s.url,
      (coalesce(e.data->>'remote_processing' IN (0,'false'),0) OR coalesce(c.config->>'remote_processing' IN (0,'false'),0)
      OR EXISTS(SELECT 1 FROM links lp JOIN entities p ON p.id=lp.to_id WHERE lp.from_id=e.id AND lp.type='project' AND p.data->>'remote_processing' IN (0,'false'))) AS private
      FROM entities e JOIN links l ON l.from_id=e.id AND l.type='project' AND l.to_id=$1 AND coalesce(l.data->>'proposed',0)=0
      JOIN sources s ON s.entity_id=e.id AND s.status='active' LEFT JOIN connectors c ON c.id=s.connector_id
      WHERE e.kind='event' AND (s.connector_id IS NULL OR c.enabled=1)
      AND julianday(e.data->>'occurred_at') BETWEEN julianday($2) AND julianday($2,'+14 days')
      ORDER BY e.data->>'occurred_at',e.id LIMIT 20";
    let mut found = Vec::new();
    for row in sql.query(query, params)? {
        if found.len() == MOST_COMPLETED {
            break;
        }
        let row = row_json(&row)?;
        let data = Data::new(row.get("data"));
        let mut event = Data::new(row.get("data"));
        match data.get("scheduled_start") {
            Some(start) => event.put("start".into(), start.clone()),
            None => drop(event.remove("start")),
        }
        if !occupies_calendar(event.value()) {
            continue;
        }
        let part = |name: &str| row.get(name).filter(|v| truthy(Some(v))).map(to_text);
        let id = part("id").unwrap_or_default();
        let at = data.get("occurred_at").cloned().unwrap_or(JsValue::Null);
        let url = part("url").unwrap_or_else(|| format!("/#/memory/entities/{id}"));
        found.push(object([
            ("id", string(&format!("calendar/{id}"))),
            ("title", row.get("title").cloned().unwrap_or(JsValue::Null)),
            ("at", at.clone()),
            ("url", string(&url)),
            (
                "text",
                string(&format!(
                    "Actividad prevista en el calendario del proyecto el {}",
                    to_text(&at)
                )),
            ),
            ("remote", JsValue::Bool(!truthy(row.get("private")))),
        ]));
    }
    Ok(found)
}

fn open_tickets(sql: &Transaction<'_>, params: &[Param]) -> Result<Vec<JsValue>> {
    let query = format!(
        "SELECT c.title,c.source FROM assistant_cases c WHERE c.project_id=$1 AND c.kind='jira' AND c.state='open'
      AND {} ORDER BY c.score DESC,c.updated_at DESC,c.id LIMIT 5",
        recent_jira("$2", "c")
    );
    let mut found = Vec::new();
    for row in sql.query(&query, params)? {
        let row = row_json(&row)?;
        let source = Data::new(row.get("source"));
        let part = |name: &str| {
            source
                .get(name)
                .map(to_text)
                .unwrap_or_else(|| "undefined".to_owned())
        };
        let due = if source.truthy("due_at") {
            format!(". Vencimiento: {}", part("due_at"))
        } else {
            String::new()
        };
        let kept = |name: &str| source.get(name).cloned().unwrap_or(JsValue::Null);
        found.push(object([
            (
                "id",
                string(&format!(
                    "jira/{}/{}",
                    part("jira_scope_site"),
                    part("issue_key")
                )),
            ),
            ("title", row.get("title").cloned().unwrap_or(JsValue::Null)),
            ("at", kept("at")),
            ("url", kept("url")),
            (
                "text",
                string(&format!(
                    "Estado observado en Jira: {}{due}",
                    part("status")
                )),
            ),
            (
                "remote",
                JsValue::Bool(source.get("remote") != Some(&JsValue::Bool(false))),
            ),
        ]));
    }
    Ok(found)
}
