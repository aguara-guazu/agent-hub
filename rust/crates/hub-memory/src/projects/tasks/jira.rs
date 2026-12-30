//! The tasks of a project that live in Jira. The memory keeps a mirror of them.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::trimmed;
use hub_js::{JsValue, iso_string, locale_compare, lower, parse_date};
use hub_store::vault::Vault;
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};
use url::Url;

use super::record_event;
use crate::cancel::Cancel;
use crate::connectors::http::{ProviderHttp, Web, WebBody, WebRequest, rich_text};
use crate::connectors::jira_settings::effective_site;
use crate::data::{Data, head, js, new_id, object, string, to_text, truthy};
use crate::error::{Error, Result};
use crate::module::{JobFailure, Reply};
use crate::projects::entities::{Entity, find, require_entity, require_writable};
use crate::sql::{one, text, write};
use crate::store::Store;

/// What a reading asks the Atlassian account of the person for.
#[derive(Clone, Debug, Default)]
pub struct JiraRequest {
    pub key: Option<String>,
    pub site: Option<String>,
    /// Agent whose account is used, when it has one.
    pub agent: Option<String>,
    /// Only what Jira changed in these minutes.
    pub updated_minutes: Option<u32>,
    /// Only these issues.
    pub issues: Vec<String>,
    /// Only what names this company.
    pub company: Option<String>,
}

pub trait JiraPages: Send + Sync {
    fn page<'a>(&'a self, issues: Vec<JsValue>, site: &'a str) -> Reply<'a, (), JobFailure>;
}

/// Reads Jira through the MCP server of the person, for who has no connector with a token.
pub trait JiraReader: Send + Sync {
    fn read<'a>(
        &'a self,
        request: JiraRequest,
        pages: &'a dyn JiraPages,
    ) -> Reply<'a, (), JobFailure>;
}

/// The ways to reach Jira.
#[derive(Clone)]
pub struct Jira {
    pub web: Arc<dyn Web>,
    pub reader: Arc<dyn JiraReader>,
}

/// Fields that an answer may leave out. One that comes as `null` is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Field {
    Category,
    IssueType,
    Priority,
    Assignee,
    DueAt,
}

#[derive(Clone, Debug)]
pub struct JiraIssue {
    pub key: String,
    pub summary: String,
    pub status: String,
    pub category: Option<String>,
    pub issue_type: Option<String>,
    pub priority: Option<String>,
    pub assignee: Option<String>,
    pub assignee_account_id: Option<String>,
    /// `YYYY-MM-DD`.
    pub due_at: Option<String>,
    pub updated: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub site: Option<String>,
    pub links: Vec<JsValue>,
    absent: HashSet<Field>,
}

fn short(value: Option<&JsValue>, units: usize) -> Option<String> {
    let value = string(value)?;
    let value = trimmed(&value);
    (!value.is_empty()).then(|| head(value, units).to_string_lossy())
}

/// The first of the values that is not `null`.
fn first<const N: usize>(values: [Option<&JsValue>; N]) -> Option<&JsValue> {
    let mut values = values.into_iter().flatten();
    values.find(|value| **value != JsValue::Null)
}

fn name_of(value: Option<&JsValue>) -> Option<String> {
    let value = value?;
    match value {
        JsValue::String(_) => short(Some(value), 200),
        _ => short(first([value.get("name"), value.get("displayName")]), 200),
    }
}

fn cloud_origin(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    let cloud = url.scheme() == "https" && url.host_str()?.ends_with(".atlassian.net");
    cloud.then(|| url.origin().ascii_serialization())
}

fn is_key(key: &str) -> bool {
    let Some((project, number)) = key.split_once('-') else {
        return false;
    };
    let rest = |c: u8| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_';
    project
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_uppercase)
        && project.len() <= 20
        && project.bytes().all(rest)
        && (1..=9).contains(&number.len())
        && number.bytes().all(|c| c.is_ascii_digit())
}

fn starts_with_day(text: &str) -> bool {
    let day = |(at, c): (usize, &u8)| match at {
        4 | 7 => *c == b'-',
        _ => c.is_ascii_digit(),
    };
    text.len() >= 10 && text.as_bytes().iter().take(10).enumerate().all(day)
}

/// Takes an issue as the REST API and the MCP server of Atlassian give it, or a flat
/// `{ key, summary, status }`.
pub fn normalize(raw: &JsValue, site: Option<&str>) -> Option<JiraIssue> {
    if !matches!(raw, JsValue::Object(_) | JsValue::Array(_)) {
        return None;
    }
    let nested = raw.get("fields");
    let nested = nested.filter(|fields| matches!(fields, JsValue::Object(_) | JsValue::Array(_)));
    let fields = nested.unwrap_or(raw);
    let either = |key: &str| first([fields.get(key), raw.get(key)]);
    let key = short(first([raw.get("key"), raw.get("issueKey")]), 60)?;
    let key = hub_js::upper(&key).into_owned();
    if !is_key(&key) {
        return None;
    }
    let summary = first([fields.get("summary"), raw.get("summary"), raw.get("title")]);
    let summary = short(summary, 500)?;
    let status = name_of(either("status"))?;
    let category = fields
        .get("status")
        .and_then(|status| status.get("statusCategory"));
    let category = first([
        category.and_then(|category| category.get("key")),
        raw.get("status_category"),
        raw.get("statusCategory"),
    ]);
    let category = short(category, 40);
    let updated = short(either("updated"), 60).and_then(|updated| parse_date(&updated));
    let origin = |key: &str| cloud_origin(&to_text(raw.get(key)?));
    let site = site
        .and_then(cloud_origin)
        .or_else(|| origin("url"))
        .or_else(|| origin("self"));
    let browse = site.as_ref().map(|site| format!("{site}/browse/{key}"));
    let url = short(raw.get("url"), 1000).or(browse);
    let description = fields.get("description").map(|description| {
        let text = match description {
            JsValue::String(_) => short(Some(description), 8000),
            _ => short(Some(&js(rich_text(Some(description)))), 8000),
        };
        text.unwrap_or_default()
    });
    let due = either("duedate").map(to_text);
    let due = due.filter(|due| starts_with_day(due));

    let carries = |keys: &[&str]| {
        let has = |key: &&str| fields.get(key).is_some() || raw.get(key).is_some();
        keys.iter().any(has)
    };
    let absent = [
        (Field::Category, category.is_some()),
        (
            Field::IssueType,
            carries(&["issuetype", "issue_type", "type"]),
        ),
        (Field::Priority, carries(&["priority"])),
        (
            Field::Assignee,
            carries(&["assignee", "assignee_account_id"]),
        ),
        (Field::DueAt, carries(&["duedate"])),
    ];
    let absent = absent.into_iter().filter(|(_, there)| !there);
    let account = fields.get("assignee").and_then(|who| who.get("accountId"));
    let links = match fields.get("issuelinks") {
        Some(JsValue::Array(links)) => links.clone(),
        _ => Vec::new(),
    };
    let link = |link: &JsValue| matches!(link, JsValue::Object(_) | JsValue::Array(_));
    Some(JiraIssue {
        issue_type: name_of(first([
            fields.get("issuetype"),
            raw.get("issue_type"),
            raw.get("type"),
        ])),
        priority: name_of(either("priority")),
        assignee: name_of(either("assignee")),
        assignee_account_id: short(first([account, raw.get("assignee_account_id")]), 200),
        due_at: due.map(|due| due[..10].to_owned()),
        updated: updated.and_then(iso_string),
        url: url.filter(|url| url.starts_with("https://")),
        links: links.into_iter().filter(link).collect(),
        absent: absent.map(|(field, _)| field).collect(),
        key,
        summary,
        status,
        category,
        description,
        site,
    })
}

/// The category of Jira decides. The name of the status only tells what is blocked or dropped, and
/// stands in for a category that did not come.
pub fn map_status(status: &str, category: Option<&str>) -> &'static str {
    let status = status.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| status.contains(word));
    if category == Some("done") {
        let dropped = says(&["cancel", "descart", "wont", "won't", "rechaz", "no se har"]);
        return if dropped { "dropped" } else { "done" };
    }
    if says(&["bloque", "block", "imped", "on hold", "en espera"]) {
        return "blocked";
    }
    match category {
        Some("indeterminate") => return "in_progress",
        Some("new") => return "todo",
        _ => {}
    }
    let done = [
        "done", "hecho", "cerrad", "closed", "resuel", "resolved", "finaliz", "complet",
    ];
    let doing = [
        "progres",
        "curso",
        "review",
        "revisi",
        "test",
        "qa",
        "desarroll",
        "doing",
    ];
    if says(&done) {
        "done"
    } else if says(&doing) {
        "in_progress"
    } else {
        "todo"
    }
}

/// What a reading changed in the mirror.
#[derive(Clone, Debug, Default)]
pub struct Mirrored {
    received: usize,
    created: usize,
    updated: usize,
    status_changed: usize,
    unchanged: usize,
    /// Keys of no project of the memory.
    unmatched: Vec<String>,
    tasks: Vec<JsValue>,
}

impl Mirrored {
    fn add(&mut self, other: Self) {
        self.received += other.received;
        self.created += other.created;
        self.updated += other.updated;
        self.status_changed += other.status_changed;
        self.unchanged += other.unchanged;
        self.unmatched.extend(other.unmatched);
        self.tasks.extend(other.tasks);
    }

    fn json(&self) -> Data {
        let mut answer = Data::default();
        answer.set("received", self.received);
        answer.set("created", self.created);
        answer.set("updated", self.updated);
        answer.set("status_changed", self.status_changed);
        answer.set("unchanged", self.unchanged);
        answer.set("unmatched", self.unmatched.clone());
        answer
    }
}

struct Owner {
    id: String,
    /// What the project declares, or else the site of the settings.
    site: Option<String>,
}

/// Every project with a key of Jira.
fn keyed(sql: &Transaction<'_>) -> Result<Vec<(String, Owner)>> {
    let query = "SELECT id,data->>'jira_project_key' AS key,\
                 COALESCE(NULLIF(data->>'jira_site_url',''),$1) AS site FROM entities WHERE \
                 kind='project' AND data->>'merged_into' IS NULL AND \
                 COALESCE(data->>'jira_project_key','')<>''";
    let rows = sql.query(query, &[effective_site(sql, None)?.into()])?;
    let owner = |row: &Row| {
        let site = row.text("site").map(str::to_owned);
        let id = text(row, "id");
        (text(row, "key"), Owner { id, site })
    };
    Ok(rows.iter().map(owner).collect())
}

/// Two sites that may be the same one: an unknown one says nothing.
fn compatible(a: Option<&str>, b: Option<&str>) -> bool {
    let known = |site: Option<&str>| site.filter(|site| !site.is_empty()).map(str::to_owned);
    match (known(a), known(b)) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// A reading with fewer fields says nothing of the others: the mirror keeps what it knew. The
/// category only stays while the status it described is the same.
fn complete(issue: &mut JiraIssue, current: &Row) {
    let known = |name: &str| current.text(name).map(str::to_owned);
    for field in std::mem::take(&mut issue.absent) {
        match field {
            Field::Category => {
                if current.text("external_status") == Some(&issue.status) {
                    issue.category = known("external_category");
                }
            }
            Field::IssueType => issue.issue_type = known("issue_type"),
            Field::Priority => issue.priority = known("priority"),
            Field::Assignee => {
                issue.assignee = known("assignee");
                issue.assignee_account_id = known("assignee_account_id");
            }
            Field::DueAt => issue.due_at = known("due_at"),
        }
    }
}

/// Writes the mirror of each issue in the project that has its key, or in `project`.
pub fn mirror(
    sql: &Transaction<'_>,
    mut issues: Vec<JiraIssue>,
    actor: &str,
    project: Option<&str>,
) -> Result<Mirrored> {
    let keyed = keyed(sql)?;
    let explicit = match project {
        Some(id) => Some(require_writable(sql, id, Some("project"))?),
        None => None,
    };
    let site = match &explicit {
        Some(project) => effective_site(sql, project.data.get("jira_site_url"))?,
        None => None,
    };
    let mut done = Mirrored {
        received: issues.len(),
        ..Mirrored::default()
    };
    issues.sort_by(|a, b| locale_compare(&a.key, &b.key));
    for mut issue in issues {
        let prefix = issue.key.split('-').next().unwrap_or_default();
        let owner = match &explicit {
            Some(project) => {
                let key = project.data.get("jira_project_key");
                let own = !truthy(key) || string(key).as_deref() == Some(prefix);
                let own = own && compatible(issue.site.as_deref(), site.as_deref());
                own.then_some((project.id.as_str(), site.as_deref()))
            }
            None => {
                let same = |(key, owner): &&(String, Owner)| {
                    key == prefix && compatible(issue.site.as_deref(), owner.site.as_deref())
                };
                match keyed.iter().filter(same).collect::<Vec<_>>().as_slice() {
                    [(_, owner)] => Some((owner.id.as_str(), owner.site.as_deref())),
                    _ => None,
                }
            }
        };
        let Some((owner, owner_site)) = owner else {
            done.unmatched.push(issue.key);
            continue;
        };
        let owner_site = owner_site.filter(|site| !site.is_empty());
        let browse = owner_site.map(|site| format!("{site}/browse/{}", issue.key));
        let url = issue.url.clone().or(browse);
        let site = issue.site.clone().or(owner_site.map(str::to_owned));
        let site = site.unwrap_or_default();
        // The same issue may be there twice, with its site and from when it was not known.
        let current = one(
            sql,
            "SELECT * FROM tasks WHERE kind='jira' AND external_key=$1 AND (external_site=$2 OR \
             (external_site='' AND project_id=$3)) ORDER BY external_site=$2 DESC",
            &[
                issue.key.as_str().into(),
                site.as_str().into(),
                owner.into(),
            ],
        )?;
        if let Some(current) = &current {
            complete(&mut issue, current);
        }
        let status = map_status(&issue.status, issue.category.as_deref());
        let task = |id: &str, key: &str| {
            object([
                ("id", js(id)),
                ("key", js(key)),
                ("status", js(status)),
                ("project_id", js(owner)),
            ])
        };
        let mut params: Vec<Param> = vec![
            owner.into(),
            issue.summary.as_str().into(),
            issue.description.clone().into(),
            status.into(),
            issue.status.as_str().into(),
            issue.category.clone().into(),
            url.clone().into(),
            issue.updated.clone().into(),
            issue.issue_type.clone().into(),
            issue.priority.clone().into(),
            issue.assignee.clone().into(),
            actor.into(),
            site.as_str().into(),
            issue.assignee_account_id.clone().into(),
            issue.due_at.clone().into(),
        ];
        let Some(current) = current else {
            let id = new_id();
            params.extend([id.as_str().into(), issue.key.as_str().into()]);
            sql.query(
                "INSERT INTO tasks(id,project_id,kind,title,description,status,origin,\
                 external_key,external_status,external_category,external_url,external_updated_at,\
                 issue_type,priority,assignee,created_by,updated_by,closed_at,external_site,\
                 assignee_account_id,due_at) VALUES($16,$1,'jira',$2,COALESCE($3,''),$4,'jira',\
                 $17,$5,$6,$7,ts($8),$9,$10,$11,$12,$12,CASE WHEN $4 IN ('done','dropped') THEN \
                 now() END,$13,$14,$15)",
                &params,
            )?;
            let detail = json!({ "jira_status": issue.status });
            record_event(sql, &id, "created", actor, None, Some(status), detail)?;
            done.created += 1;
            done.tasks.push(task(&id, &issue.key));
            continue;
        };
        let id = text(&current, "id");
        let instant = |text: Option<&str>| text.and_then(parse_date);
        let known = instant(current.text("external_updated_at"));
        let read = instant(issue.updated.as_deref());
        // A late mirror or an old copy of an agent does not undo a newer reading.
        if let (Some(read), Some(known)) = (read, known)
            && read < known
        {
            done.unchanged += 1;
            continue;
        }
        let differs = |name: &str, value: Option<&str>| current.text(name) != value;
        let changed = differs("title", Some(&issue.summary))
            || differs("external_status", Some(&issue.status))
            || differs("assignee", issue.assignee.as_deref())
            || differs("assignee_account_id", issue.assignee_account_id.as_deref())
            || differs("due_at", issue.due_at.as_deref())
            || differs("priority", issue.priority.as_deref())
            || differs("project_id", Some(owner))
            || differs("status", Some(status))
            || (issue.description.is_some()
                && differs("description", issue.description.as_deref()))
            || differs("issue_type", issue.issue_type.as_deref())
            || differs("external_category", issue.category.as_deref())
            || (url.is_some() && differs("external_url", url.as_deref()))
            || differs("external_site", Some(&site));
        if !changed {
            if let Some(updated) = issue.updated {
                let query = "UPDATE tasks SET external_updated_at=ts($2) WHERE id=$1";
                sql.query(query, &[id.into(), updated.into()])?;
            }
            done.unchanged += 1;
            continue;
        }
        params.push(id.as_str().into());
        sql.query(
            "UPDATE tasks SET project_id=$1,title=$2,description=CASE WHEN $3 IS NULL THEN \
             description ELSE $3 END,status=$4,external_status=$5,external_category=$6,\
             external_url=COALESCE($7,external_url),external_updated_at=COALESCE(ts($8),\
             external_updated_at),issue_type=$9,priority=$10,assignee=$11,updated_by=$12,\
             updated_at=now(),closed_at=CASE WHEN $4 IN ('done','dropped') THEN \
             COALESCE(closed_at,now()) ELSE NULL END,external_site=$13,assignee_account_id=$14,\
             due_at=$15 WHERE id=$16",
            &params,
        )?;
        let (before, named) = (current.text("status"), current.text("external_status"));
        let moved = before != Some(status) || named != Some(&issue.status);
        let (action, detail) = match moved {
            true => (
                "status",
                json!({ "jira_status_before": named, "jira_status": issue.status }),
            ),
            false => ("updated", json!({})),
        };
        record_event(sql, &id, action, actor, before, Some(status), detail)?;
        done.status_changed += usize::from(moved);
        done.updated += 1;
        done.tasks.push(task(&id, &issue.key));
    }
    Ok(done)
}

/// A connector whose token can read a site.
struct Access {
    origin: String,
    headers: Vec<(&'static str, String)>,
}

/// The connector of `site`, or the first one when the project names none.
fn access(sql: &Transaction<'_>, vault: &Vault, site: Option<&str>) -> Result<Option<Access>> {
    let connectors = sql.query(
        "SELECT id,config FROM connectors WHERE provider='jira' ORDER BY enabled DESC,created_at",
        &[],
    )?;
    for connector in &connectors {
        let config = Data::new(connector.json("config")?);
        let address = config.get("site_url").map(to_text).unwrap_or_default();
        let Ok(address) = Url::parse(&address) else {
            continue;
        };
        let origin = address.origin().ascii_serialization();
        if site.is_some_and(|site| site != origin) {
            continue;
        }
        let Some(credentials) = vault.read(&text(connector, "id"))? else {
            continue;
        };
        let field = |key: &str| {
            let value = string(credentials.expose().get(key));
            value.filter(|value| !value.is_empty())
        };
        if let (Some(email), Some(token)) = (field("email"), field("token")) {
            let login = STANDARD.encode(format!("{email}:{token}"));
            let headers = vec![
                ("Authorization", format!("Basic {login}")),
                ("Accept", "application/json".to_owned()),
            ];
            return Ok(Some(Access { origin, headers }));
        }
    }
    Ok(None)
}

struct Pages<'a> {
    store: &'a Store,
    actor: String,
    project: String,
    done: Mutex<Mirrored>,
}

impl Pages<'_> {
    async fn mirror(&self, issues: Vec<JiraIssue>) -> Result<()> {
        let (actor, project) = (self.actor.clone(), self.project.clone());
        let work = move |sql: &Transaction<'_>| mirror(sql, issues, &actor, Some(&project));
        let done = write(&self.store.context.db, work).await?;
        let mut all = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        all.add(done);
        Ok(())
    }
}

impl JiraPages for Pages<'_> {
    fn page<'a>(&'a self, issues: Vec<JsValue>, site: &'a str) -> Reply<'a, (), JobFailure> {
        Box::pin(async move {
            let issues: Option<Vec<_>> = issues
                .iter()
                .map(|issue| normalize(issue, Some(site)))
                .collect();
            let incomplete = "Jira devolvió un issue incompleto; vuelve a sincronizar";
            let issues = issues.ok_or_else(|| ContractError::new(502, incomplete))?;
            Ok(self.mirror(issues).await?)
        })
    }
}

/// Reads the issues of a project with a token, or else with the account of the person, and
/// refreshes their mirror. `since` limits it to what changed in those minutes: a date relative to
/// now does not depend on the time zone of the account. Tells also whether a token was used.
async fn pull(
    store: &Store,
    jira: &Jira,
    project: &Entity,
    actor: &str,
    agent: Option<&str>,
    since: Option<u32>,
) -> Result<(Mirrored, bool), JobFailure> {
    let key = string(project.data.get("jira_project_key")).unwrap_or_default();
    let (own, vault) = (
        project.data.get("jira_site_url").cloned(),
        store.context.vault.clone(),
    );
    let known = move |sql: &Transaction<'_>| {
        let site = effective_site(sql, own.as_ref())?;
        Ok((access(sql, &vault, site.as_deref())?, site))
    };
    let (access, site) = store.read(known).await?;
    let since = since.filter(|minutes| *minutes > 0);
    let pages = Pages {
        store,
        actor: format!("{actor}:jira-sync"),
        project: project.id.clone(),
        done: Mutex::default(),
    };
    let token = access.is_some();
    match access {
        Some(access) => {
            let issues = search(jira, &access, &key, since).await?;
            pages.mirror(issues).await?;
        }
        None => {
            let request = JiraRequest {
                key: Some(key),
                site,
                agent: agent.map(str::to_owned),
                updated_minutes: since,
                ..JiraRequest::default()
            };
            jira.reader.read(request, &pages).await?;
        }
    }
    let done = pages.done.into_inner();
    Ok((done.unwrap_or_else(PoisonError::into_inner), token))
}

async fn search(
    jira: &Jira,
    access: &Access,
    key: &str,
    since: Option<u32>,
) -> Result<Vec<JiraIssue>, JobFailure> {
    let http = ProviderHttp::new(jira.web.clone(), Cancel::never());
    let url = format!("{}/rest/api/3/search/jql", access.origin);
    let window = since.map(|minutes| format!(" AND updated >= -{minutes}m"));
    let window = window.unwrap_or_default();
    let query = format!("project = \"{key}\"{window} ORDER BY updated DESC");
    let fields = [
        "summary",
        "status",
        "issuetype",
        "priority",
        "assignee",
        "duedate",
        "updated",
    ];
    let mut body = Data::default();
    body.set("jql", query);
    body.set("maxResults", 100);
    body.set("fields", fields.to_vec());
    let (mut issues, mut seen) = (Vec::new(), HashSet::new());
    loop {
        let page = http.json(&url, &access.headers, Some(body.value())).await?;
        if let Some(JsValue::Array(found)) = page.get("issues") {
            let site = Some(access.origin.as_str());
            issues.extend(found.iter().filter_map(|issue| normalize(issue, site)));
        }
        let next = string(page.get("nextPageToken")).filter(|next| !next.is_empty());
        let Some(next) = next.filter(|_| !truthy(page.get("isLast"))) else {
            return Ok(issues);
        };
        body.set("nextPageToken", next.as_str());
        let message = "Jira repitió un cursor de búsqueda";
        check(seen.insert(next), message, 502)?;
    }
}

/// Brings the mirror of a project up to date before something is decided on its tasks. `false`
/// when it has no key of Jira.
pub async fn refresh(
    store: &Store,
    jira: &Jira,
    project: &str,
    actor: &str,
    since: Option<u32>,
) -> Result<bool, JobFailure> {
    let project = project.to_owned();
    let project = store.read(move |sql| require_writable(sql, &project, Some("project")));
    let project = project.await?;
    if !project.data.truthy("jira_project_key") {
        return Ok(false);
    }
    pull(store, jira, &project, actor, None, since).await?;
    Ok(true)
}

/// What an agent already read, or everything of one project or of all of them.
pub async fn sync(
    store: &Store,
    jira: &Jira,
    input: &Value,
    actor: &str,
    agent: Option<&str>,
) -> Result<JsValue, JobFailure> {
    let project = input["project_id"].as_str().map(str::to_owned);
    if let Some(given) = input["issues"].as_array() {
        let site = input["site_url"].as_str().map(str::to_owned);
        let read = |issue| normalize(&JsValue::from(issue), site.as_deref());
        let issues: Vec<JiraIssue> = given.iter().filter_map(read).collect();
        let invalid = given.len() - issues.len();
        let actor = match input["source"] == "mcp_mirror" {
            true => format!("{actor}:jira-mirror"),
            false => actor.to_owned(),
        };
        let work = move |sql: &Transaction<'_>| mirror(sql, issues, &actor, project.as_deref());
        let done = store.change(work).await?;
        let mut answer = done.json();
        answer.put("tasks".into(), JsValue::Array(done.tasks));
        answer.set("invalid", invalid);
        answer.set("mode", "issues");
        return Ok(answer.into_value());
    }
    let wanted = move |sql: &Transaction<'_>| match &project {
        Some(project) => Ok(vec![require_writable(sql, project, Some("project"))?]),
        None => find(
            sql,
            "SELECT * FROM entities WHERE kind='project' AND data->>'merged_into' IS NULL AND \
             COALESCE(data->>'jira_project_key','')<>'' ORDER BY title",
            &[],
        ),
    };
    let projects = store.read(wanted).await?;
    let message = "Ningún proyecto tiene configurada su clave de Jira";
    check(!projects.is_empty(), message, 409)?;
    let (mut all, mut read) = (Mirrored::default(), Vec::new());
    for project in &projects {
        let key = project.data.get("jira_project_key");
        let message = format!(
            "Configura la clave de Jira del proyecto «{}» en su sección de tareas",
            project.title
        );
        check(truthy(key), &message, 409)?;
        let (done, token) = pull(store, jira, project, actor, agent, None).await?;
        let mut told = Data::default();
        told.set("id", project.id.as_str());
        told.set("title", project.title.as_str());
        told.put("key".into(), key.cloned().unwrap_or(JsValue::Null));
        told.set("received", done.received);
        if !token {
            told.set("connection", "mcp");
        }
        read.push(told.into_value());
        all.add(done);
        let id = project.id.clone();
        let query = "UPDATE entities SET \
                     data=jsonb_merge(data,json_object('jira_synced_at',now())) WHERE id=$1";
        store
            .change(move |sql| Ok(sql.query(query, &[id.into()]).map(|_| ())?))
            .await?;
    }
    let mut answer = all.json();
    answer.put("projects".into(), JsValue::Array(read));
    answer.set("mode", "server");
    Ok(answer.into_value())
}

/// One request about an issue.
async fn ask(
    jira: &Jira,
    access: &Access,
    key: &str,
    path: &str,
    body: Option<JsValue>,
) -> Result<JsValue, JobFailure> {
    let request = WebRequest {
        method: if body.is_some() { "POST" } else { "GET" },
        url: format!("{}/rest/api/3/issue/{key}{path}", access.origin),
        headers: access.headers.clone(),
        body: body.map(WebBody::Json),
        timeout: Duration::from_secs(30),
    };
    let answer = jira.web.send(request).await?;
    let message = format!("Jira rechazó el cambio en {key} (HTTP {})", answer.status);
    let status = match answer.status {
        401 | 403 => 409,
        _ => 502,
    };
    check(answer.ok(), &message, status)?;
    match answer.status {
        204 => Ok(JsValue::Null),
        _ => answer.json(),
    }
}

/// Moves an issue or comments it with the token of the connector, and reads it back.
pub async fn push(
    store: &Store,
    jira: &Jira,
    task: &Row,
    change: &Value,
    actor: &str,
) -> Result<(), JobFailure> {
    let (key, project) = (text(task, "external_key"), task.text("project_id"));
    let (own, vault) = (project.map(str::to_owned), store.context.vault.clone());
    let named = task.text("external_site").filter(|site| !site.is_empty());
    let named = named.map(str::to_owned);
    let known = move |sql: &Transaction<'_>| {
        let project = match &own {
            Some(id) => Some(require_entity(sql, id, Some("project"))?),
            None => None,
        };
        let site = project
            .as_ref()
            .and_then(|own| own.data.get("jira_site_url"));
        let site = effective_site(sql, site)?;
        let message = "Esta tarea pertenece a un sitio de Jira distinto del que usa ahora el \
                       proyecto. Revisa el sitio del proyecto antes de modificarla.";
        check(compatible(named.as_deref(), site.as_deref()), message, 409)?;
        access(sql, &vault, named.or(site).as_deref())
    };
    let message = format!(
        "No hay un conector de Jira con token. Actualiza {key} con el MCP de Jira; el hub refleja \
         el cambio en esta tarea automáticamente."
    );
    let access = store.read(known).await?;
    let access = access.ok_or_else(|| ContractError::new(409, message))?;

    if let Some(wanted) = change["transition"].as_str() {
        let offered = ask(jira, &access, &key, "/transitions", None).await?;
        let offered = match offered.get("transitions") {
            Some(JsValue::Array(offered)) => offered.as_slice(),
            _ => &[],
        };
        let target = |offer: &JsValue| string(offer.get("to").and_then(|to| to.get("name")));
        let same = |name: Option<String>| name.is_some_and(|name| lower(&name) == lower(wanted));
        let chosen = offered.iter().find(|offer| {
            string(offer.get("id")).as_deref() == Some(wanted)
                || same(string(offer.get("name")))
                || same(target(offer))
        });
        let names = offered
            .iter()
            .map(|offer| target(offer).or_else(|| string(offer.get("name"))));
        let names: Vec<String> = names.map(Option::unwrap_or_default).collect();
        let message = format!(
            "Jira no ofrece la transición «{wanted}» para {key}. Disponibles: {}",
            names.join(", ")
        );
        let chosen = chosen.ok_or_else(|| ContractError::new(409, message))?;
        let id = chosen.get("id").cloned().unwrap_or(JsValue::Null);
        let body = object([("transition", object([("id", id)]))]);
        ask(jira, &access, &key, "/transitions", Some(body)).await?;
    }
    let comment = change["comment"].as_str();
    if let Some(comment) = comment {
        let body = json!({ "body": { "type": "doc", "version": 1, "content": [{
            "type": "paragraph",
            "content": [{ "type": "text", "text": comment }],
        }] } });
        ask(jira, &access, &key, "/comment", Some(JsValue::from(&body))).await?;
    }
    let path = "?fields=summary,status,issuetype,priority,assignee,updated";
    let fresh = ask(jira, &access, &key, path, None).await?;
    let fresh = normalize(&fresh, Some(&access.origin));
    let said = comment.map(|comment| head(comment, 2000).to_string_lossy());
    let (id, project) = (text(task, "id"), project.map(str::to_owned));
    let actor = actor.to_owned();
    let work = move |sql: &Transaction<'_>| {
        if let Some(fresh) = fresh {
            mirror(sql, vec![fresh], &actor, project.as_deref())?;
        }
        if let Some(said) = said {
            let detail = json!({ "text": said });
            record_event(sql, &id, "jira_comment", &actor, None, None, detail)?;
        }
        Ok::<_, Error>(())
    };
    Ok(store.change(work).await?)
}
