//! Jira as the assistant reads it: always the current state, scoped to the project.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::JsValue;
use hub_store::{Param, Transaction};
use regress::Regex;
use serde_json::Value;

use super::context::terms;
use super::signal::string;
use super::words;
use crate::cancel::Cancel;
use crate::connectors::jira_settings::{effective_site, site_url};
use crate::data::{Data, list, object, to_text, truthy};
use crate::error::{Error, Result};
use crate::module::{JobFailure, Reply};
use crate::projects::tasks::jira::{
    JiraIssue, JiraPages, JiraReader, JiraRequest, map_status, normalize,
};
use crate::sql::{exists, one, text};
use crate::store::Store;

const MOST_KEYS: usize = 30;
const MOST_EVIDENCE: usize = 8;
const UNAVAILABLE: &str = "La lectura de Jira por MCP está desactivada";

fn refused(status: u16, message: impl Into<String>) -> Error {
    ContractError::new(status, message).into()
}

fn require(holds: bool, status: u16, message: &str) -> Result<()> {
    if holds {
        Ok(())
    } else {
        Err(refused(status, message))
    }
}

#[derive(Clone, Debug)]
pub struct LiveIssue {
    pub issue: JiraIssue,
    /// Whether its content may reach a remote model.
    pub remote: bool,
}

/// `profile` is a parsed profile.
pub fn assigned_to_owner(profile: &Value, issue: &LiveIssue) -> bool {
    let owner = profile["jira_owner"].as_str().unwrap_or_default();
    !owner.is_empty() && issue.issue.assignee_account_id.as_deref() == Some(owner)
}

fn pattern(source: &'static str, flags: &str) -> Option<Regex> {
    Regex::with_flags(source, flags).ok()
}

static KEY: LazyLock<Option<Regex>> =
    LazyLock::new(|| pattern(r"\b[A-Z][A-Z0-9_]{0,19}-\d{1,9}\b", "gi"));

fn keys_in(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let matches = KEY.iter().flat_map(|p| p.find_iter(text));
    for key in matches.filter_map(|m| text.get(m.range())) {
        let key = key.to_uppercase();
        if !found.contains(&key) {
            found.push(key);
        }
    }
    found.truncate(MOST_KEYS);
    found
}

fn key_of(text: &str) -> Option<String> {
    keys_in(text).into_iter().next()
}

fn captured(source: &'static str, flags: &str, text: &str) -> Option<String> {
    let found = pattern(source, flags)?.find(text)?;
    text.get(found.group(1)?).map(str::to_owned)
}

/// What a saved case says about its ticket. `row` has `source` and `title`.
pub fn case_issue_key(row: &JsValue) -> Option<String> {
    let source = Data::new(row.get("source"));
    let part = |key: &str| source.some(key).map(to_text).unwrap_or_default();
    let url = captured(r"\/browse\/([A-Z][A-Z0-9_]*-\d+)\b", "i", &part("url"));
    key_of(&part("issue_key"))
        .or_else(|| url.and_then(|url| key_of(&url)))
        .or_else(|| key_of(&row.get("title").map(to_text).unwrap_or_default()))
}

fn issue_url(issue: &LiveIssue) -> String {
    let site = issue.issue.site.as_deref().unwrap_or("null");
    format!("{site}/browse/{}", issue.issue.key)
}

pub fn issue_evidence(live: &LiveIssue) -> JsValue {
    let issue = &live.issue;
    let labelled = |label: &str, value: &Option<String>| {
        let value = value.as_deref().filter(|v| !v.is_empty())?;
        Some(format!("{label}{value}"))
    };
    let details = [
        Some(format!("Estado en Jira: {}", issue.status)),
        labelled("Asignación: ", &issue.assignee),
        labelled("Vencimiento: ", &issue.due_at),
        labelled("Prioridad: ", &issue.priority),
        labelled("Actualización: ", &issue.updated),
        issue
            .description
            .as_deref()
            .map(|d| crate::data::head(d, 1400).to_string_lossy())
            .filter(|d| !d.is_empty()),
    ];
    let details: Vec<String> = details.into_iter().flatten().collect();
    let site = issue.site.as_deref().unwrap_or("null");
    object([
        ("id", string(&format!("jira/{site}/{}", issue.key))),
        (
            "title",
            string(&format!("{} · {}", issue.key, issue.summary)),
        ),
        ("text", string(&details.join("\n"))),
        ("at", string(issue.updated.as_deref().unwrap_or_default())),
        ("url", string(&issue_url(live))),
        ("remote", JsValue::Bool(live.remote)),
    ])
}

struct ProjectScope {
    key: Option<String>,
    site: Option<String>,
    company: Option<String>,
    title: String,
    private: bool,
}

fn forbids(value: Option<&JsValue>) -> bool {
    match value {
        Some(JsValue::Bool(false)) => true,
        Some(JsValue::Number(n)) => *n == 0.0,
        Some(JsValue::String(s)) => s.to_string_lossy() == "false",
        _ => false,
    }
}

fn scope(sql: &Transaction<'_>, project: &str) -> Result<ProjectScope> {
    let query =
        "SELECT p.title,p.data,c.title AS company,c.data->>'remote_processing' AS company_remote
      FROM entities p LEFT JOIN entities c ON c.id=p.data->>'company_id' AND c.kind='company'
      WHERE p.kind='project' AND p.id=$1";
    let row = one(sql, query, &[project.into()])?;
    let row = row.ok_or_else(|| refused(404, "Proyecto inexistente"))?;
    let row = crate::sql::json(&row)?;
    let data = Data::new(row.get("data"));
    let company = [row.get("company"), data.get("empresa"), data.get("cliente")]
        .into_iter()
        .filter_map(crate::data::string)
        .find(|name| !super::trimmed(name).is_empty());
    Ok(ProjectScope {
        key: data.string("jira_project_key").filter(|k| !k.is_empty()),
        site: effective_site(sql, data.get("jira_site_url"))?,
        company,
        title: row.get("title").map(to_text).unwrap_or_default(),
        private: forbids(data.get("remote_processing")) || forbids(row.get("company_remote")),
    })
}

/// Whether what Jira says about `keys` may leave the machine, and which of them may not.
fn privacy(
    sql: &Transaction<'_>,
    project: &str,
    site: Option<&str>,
    keys: &[String],
    local: bool,
) -> Result<(bool, HashSet<String>)> {
    let site: Param = site.map_or(Param::Null, Into::into);
    let query = "SELECT 1 FROM connectors c WHERE c.provider='jira'
      AND ($2 IS NULL OR rtrim(c.config->>'site_url','/')=$2)
      AND (json_array_length(c.project_ids)=0 OR EXISTS(SELECT 1 FROM json_each(c.project_ids) WHERE value=$1))
      AND c.config->>'remote_processing' IN (0,'false') LIMIT 1";
    let restricted = exists(sql, query, &[project.into(), site.clone()])?;
    let mut private = HashSet::new();
    if !keys.is_empty() {
        let query = "SELECT DISTINCT e.data->>'key' AS key FROM entities e
      LEFT JOIN sources s ON s.entity_id=e.id LEFT JOIN connectors c ON c.id=s.connector_id
      WHERE e.kind='issue' AND e.data->>'key' IN (SELECT value FROM json_each($3))
      AND ((s.url=$2||'/browse/'||(e.data->>'key')) OR (EXISTS(SELECT 1 FROM links l WHERE l.from_id=e.id AND l.type='project' AND l.to_id=$1)
        AND ($2 IS NULL OR coalesce(rtrim(c.config->>'site_url','/'),$2)=$2)))
      AND (e.data->>'remote_processing' IN (0,'false') OR c.config->>'remote_processing' IN (0,'false') OR EXISTS(
        SELECT 1 FROM links l JOIN entities p ON p.id=l.to_id WHERE l.from_id=e.id AND l.type='project' AND p.data->>'remote_processing' IN (0,'false')))";
        for row in sql.query(query, &[project.into(), site, list(keys)])? {
            private.insert(text(&row, "key"));
        }
    }
    Ok((!local && !restricted, private))
}

#[derive(Clone, Default)]
struct Query {
    key: Option<String>,
    site: Option<String>,
    issues: Vec<String>,
    company: Option<String>,
}

#[derive(Default)]
struct Collected {
    origin: Option<String>,
    issues: Vec<JiraIssue>,
}

struct Pages<'a> {
    query: &'a Query,
    cancel: &'a Cancel,
    available: &'a (dyn Fn() -> bool + Send + Sync),
    collected: Mutex<Collected>,
}

fn aborted() -> Error {
    refused(500, "This operation was aborted")
}

impl Pages<'_> {
    fn collected(&self) -> MutexGuard<'_, Collected> {
        self.collected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self, page: &[JsValue], site: &str) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(aborted());
        }
        require((self.available)(), 409, UNAVAILABLE)?;
        let mut collected = self.collected();
        let normalized = site_url(&string(site)).ok().filter(|found| {
            self.query.site.as_ref().is_none_or(|asked| asked == found)
                && collected.origin.as_ref().is_none_or(|known| known == found)
        });
        let origin = normalized.ok_or_else(|| refused(502, "El MCP devolvió otro sitio Jira"))?;
        collected.origin = Some(origin.clone());
        let project_of = |key: &str| key.split('-').next().unwrap_or_default().to_owned();
        for raw in page {
            let item = normalize(raw, Some(&origin));
            let mut item =
                item.ok_or_else(|| refused(502, "El MCP devolvió un ticket de Jira incompleto"))?;
            if let Some(key) = &self.query.key {
                require(
                    &project_of(&item.key) == key,
                    502,
                    "Jira devolvió tickets de otro proyecto",
                )?;
            }
            if !self.query.issues.is_empty() && !self.query.issues.contains(&item.key) {
                continue;
            }
            let named = raw
                .get("fields")
                .and_then(|f| f.get("project"))
                .and_then(|p| crate::data::string(p.get("key")))
                .filter(|k| !k.is_empty());
            require(
                named.is_none_or(|named| project_of(&item.key) == named),
                502,
                "Jira devolvió una clave de otro proyecto",
            )?;
            require(
                !collected.issues.iter().any(|known| known.key == item.key),
                502,
                "Jira repitió un ticket entre los resultados de la consulta",
            )?;
            item.url = Some(format!("{origin}/browse/{}", item.key));
            collected.issues.push(item);
        }
        Ok(())
    }
}

impl JiraPages for Pages<'_> {
    fn page<'a>(&'a self, issues: Vec<JsValue>, site: &'a str) -> Reply<'a, (), JobFailure> {
        let taken = self.take(&issues, site).map_err(|error| match error {
            Error::Refused(error) => JobFailure::from(error),
            Error::Store(_) => JobFailure::from(ContractError::internal()),
        });
        Box::pin(async { taken })
    }
}

struct Read {
    remote: bool,
    /// One of the asked keys belongs to another project of the Hub.
    outside: bool,
    issues: Vec<LiveIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Verified,
    NotVisible,
    Unavailable,
    NotApplicable,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::NotVisible => "not_visible",
            Self::Unavailable => "unavailable",
            Self::NotApplicable => "not_applicable",
        }
    }
}

/// What Jira says now about a question or a case.
#[derive(Clone, Debug)]
pub struct LiveEvidence {
    pub status: Status,
    pub detail: String,
    pub evidence: Vec<JsValue>,
    pub remote: Option<bool>,
    /// The only ticket of a Jira case is closed.
    pub resolved: Option<bool>,
}

impl LiveEvidence {
    pub fn to_js(&self) -> JsValue {
        let mut entries = vec![
            ("status".into(), string(self.status.name())),
            ("detail".into(), string(&self.detail)),
            ("evidence".into(), JsValue::Array(self.evidence.clone())),
        ];
        if let Some(remote) = self.remote {
            entries.push(("remote".into(), JsValue::Bool(remote)));
        }
        if let Some(resolved) = self.resolved {
            entries.push(("resolved".into(), JsValue::Bool(resolved)));
        }
        JsValue::Object(entries)
    }

    fn empty(status: Status, detail: impl Into<String>, remote: Option<bool>) -> Self {
        let unknown = (status == Status::Unavailable).then_some(false);
        Self {
            status,
            detail: detail.into(),
            evidence: Vec::new(),
            remote: remote.or(unknown),
            resolved: None,
        }
    }
}

/// The client a text names: quoted after its label, or capitalized words after it.
fn prospect(text: &str) -> Option<String> {
    captured(
        r#"\b(?:cliente(?: potencial)?|empresa|prospecto|company|client)(?:\s*[:=])?\s+[«“"]([^»”"\n]{2,100})[»”"]"#,
        "iu",
        text,
    )
    .or_else(|| {
        captured(
            r"\b(?:[Cc]liente(?: potencial)?|[Ee]mpresa|[Pp]rospecto|[Cc]ompany|[Cc]lient)(?:\s*[:=])?\s+(\p{Lu}[\p{L}\d.-]*(?:\s+\p{Lu}[\p{L}\d.-]*){0,3})",
            "u",
            text,
        )
    })
}

fn includes_phrase(text: &str, phrase: &str) -> bool {
    format!(" {} ", words(text)).contains(&format!(" {} ", words(phrase)))
}

fn matches(source: &'static str, text: &str) -> bool {
    pattern(source, "i").is_some_and(|p| p.find(text).is_some())
}

fn closed(issue: &JiraIssue) -> bool {
    matches!(
        map_status(&issue.status, issue.category.as_deref()),
        "done" | "dropped"
    )
}

struct Asked<'a> {
    project: &'a str,
    /// The Jira case in question.
    row: Option<&'a JsValue>,
    question: &'a str,
    text: &'a str,
    /// Name of the Slack channel of the case.
    channel: String,
}

/// What [`AssistantJira::evidence`] knows about privacy before a failure.
#[derive(Default)]
struct Tried {
    scope: Option<(Option<String>, bool)>,
    keys: Vec<String>,
}

pub struct AssistantJira {
    store: Store,
    reader: Option<Arc<dyn JiraReader>>,
}

impl AssistantJira {
    pub fn new(store: Store, reader: Option<Arc<dyn JiraReader>>) -> Self {
        Self { store, reader }
    }

    fn available(&self) -> bool {
        let switches = &self.store.context.switches;
        [
            ModuleId::Assistants,
            ModuleId::Memory,
            ModuleId::Connections,
            ModuleId::Mcp,
        ]
        .into_iter()
        .all(|module| switches.enabled(module))
    }

    async fn scope(&self, project: &str) -> Result<ProjectScope> {
        let project = project.to_owned();
        self.store.read(move |sql| scope(sql, &project)).await
    }

    async fn privacy(
        &self,
        project: &str,
        site: Option<String>,
        keys: Vec<String>,
        local: bool,
    ) -> Result<(bool, HashSet<String>)> {
        let project = project.to_owned();
        self.store
            .read(move |sql| privacy(sql, &project, site.as_deref(), &keys, local))
            .await
    }

    async fn read(
        &self,
        project: &str,
        query: Query,
        before: &ProjectScope,
        cancel: &Cancel,
    ) -> Result<Read> {
        if cancel.is_cancelled() {
            return Err(aborted());
        }
        let available = || self.available();
        require(available(), 409, UNAVAILABLE)?;
        let reader = self
            .reader
            .as_ref()
            .ok_or_else(|| refused(409, "Falta la conexión de lectura de Jira por MCP"))?;
        let pages = Pages {
            query: &query,
            cancel,
            available: &available,
            collected: Mutex::default(),
        };
        let request = JiraRequest {
            key: query.key.clone(),
            site: query.site.clone(),
            issues: query.issues.clone(),
            company: query.company.clone(),
            ..JiraRequest::default()
        };
        let done = cancel.or(reader.read(request, &pages)).await;
        done.ok_or_else(aborted)?
            .map_err(|failure| match failure.error {
                Some(error) => Error::Refused(*error),
                None => aborted(),
            })?;
        let collected = std::mem::take(&mut *pages.collected());
        if cancel.is_cancelled() {
            return Err(aborted());
        }
        let origin = collected.origin.filter(|_| available());
        let origin = origin
            .ok_or_else(|| refused(502, "No se pudo confirmar la lectura del proyecto en Jira"))?;
        let current = self.scope(project).await?;
        require(
            current.key == before.key
                && current.site == before.site
                && current.company == before.company,
            409,
            "El sitio, la clave o la empresa vinculada al proyecto cambió durante la consulta a Jira",
        )?;
        // A company search can match tickets managed for other Hub projects on this Jira site.
        let mut others: HashSet<String> = HashSet::new();
        if query.key.is_none() {
            let (project, origin) = (project.to_owned(), origin.clone());
            let reserved = self.store.read(move |sql| {
                let query = "SELECT data->>'jira_project_key' AS key FROM entities
      WHERE kind='project' AND id<>$1 AND data->>'jira_project_key' IS NOT NULL AND data->>'merged_into' IS NULL
      AND coalesce(nullif(data->>'jira_site_url',''),(SELECT value->>'default_site_url' FROM settings WHERE key='jira'),$2)=$2";
                let rows = sql.query(query, &[project.as_str().into(), origin.as_str().into()])?;
                Ok(rows.iter().map(|row| text(row, "key")).collect())
            });
            others = reserved.await?;
        }
        let prefix = |key: &str| key.split('-').next().unwrap_or_default().to_owned();
        let found: Vec<JiraIssue> = collected
            .issues
            .into_iter()
            .filter(|issue| {
                let description = issue.description.as_deref().unwrap_or_default();
                !others.contains(&prefix(&issue.key))
                    && query.company.as_ref().is_none_or(|company| {
                        includes_phrase(&format!("{} {description}", issue.summary), company)
                    })
            })
            .collect();
        let mut keys = query.issues.clone();
        for issue in &found {
            if !keys.contains(&issue.key) {
                keys.push(issue.key.clone());
            }
        }
        let local = before.private || current.private;
        let (remote, private) = self.privacy(project, Some(origin), keys, local).await?;
        Ok(Read {
            remote: remote && !query.issues.iter().any(|key| private.contains(key)),
            outside: query.issues.iter().any(|key| others.contains(&prefix(key))),
            issues: found
                .into_iter()
                .map(|issue| LiveIssue {
                    remote: remote && !private.contains(&issue.key),
                    issue,
                })
                .collect(),
        })
    }

    /// Only a complete, project-wide read can retire an alert for a ticket that disappeared.
    /// `None` when the project has no Jira key.
    pub async fn project_issues(
        &self,
        project: &str,
        cancel: &Cancel,
    ) -> Result<Option<Vec<LiveIssue>>> {
        let scope = self.scope(project).await?;
        let Some(key) = scope.key.clone() else {
            return Ok(None);
        };
        let query = Query {
            key: Some(key),
            site: scope.site.clone(),
            ..Query::default()
        };
        Ok(Some(
            self.read(project, query, &scope, cancel).await?.issues,
        ))
    }

    /// `row` is the case in question, when the question is about one.
    pub async fn evidence(
        &self,
        project: &str,
        row: Option<&JsValue>,
        question: &str,
        cancel: &Cancel,
    ) -> Result<LiveEvidence> {
        let part = |value: Option<&JsValue>| value.filter(|v| truthy(Some(v))).map(to_text);
        let kind = row.and_then(|r| crate::data::string(r.get("kind")));
        let focused = kind.as_deref() == Some("jira");
        let text = [
            row.and_then(|r| part(r.get("title"))),
            row.and_then(|r| part(r.get("source").and_then(|s| s.get("text")))),
            Some(question.to_owned()).filter(|q| !q.is_empty()),
        ];
        let text = text.into_iter().flatten().collect::<Vec<_>>().join("\n");
        let mut tried = Tried {
            keys: if focused { Vec::new() } else { keys_in(&text) },
            ..Tried::default()
        };
        if !focused
            && kind.as_deref() != Some("slack")
            && tried.keys.is_empty()
            && !matches(r"\b(jira|tickets?|issues?|tareas?|backlog)\b", question)
        {
            return Ok(LiveEvidence::empty(Status::NotApplicable, "", None));
        }
        let channel = row
            .filter(|_| kind.as_deref() == Some("slack"))
            .and_then(|r| r.get("source").and_then(|s| s.get("channel_name")))
            .filter(|name| **name != JsValue::Null)
            .map(to_text)
            .unwrap_or_default();
        let row = row.filter(|_| focused);
        let asked = Asked {
            project,
            row,
            question,
            text: &text,
            channel,
        };
        match self.look(&asked, &mut tried, cancel).await {
            Ok(found) => Ok(found),
            Err(error) => {
                if cancel.is_cancelled() {
                    return Err(aborted());
                }
                let remote = match tried.scope.take() {
                    Some((site, local)) => {
                        let keys = tried.keys.clone();
                        let (remote, private) = self.privacy(project, site, keys, local).await?;
                        remote && !tried.keys.iter().any(|key| private.contains(key))
                    }
                    None => false,
                };
                let message = match &error {
                    Error::Refused(error) => {
                        crate::data::head(&error.message, 260).to_string_lossy()
                    }
                    Error::Store(_) => "Error de lectura.".to_owned(),
                };
                Ok(LiveEvidence::empty(
                    Status::Unavailable,
                    format!("No se pudo verificar Jira por MCP. {message}"),
                    Some(remote),
                ))
            }
        }
    }
}

impl AssistantJira {
    /// Narrows `keys` and `site` to the ticket of a case. The error side is the answer to give.
    async fn case_ticket(
        &self,
        project: &str,
        row: &JsValue,
        site: &mut Option<String>,
    ) -> Result<std::result::Result<String, &'static str>> {
        let mut key = case_issue_key(row);
        let source = Data::new(row.get("source"));
        let url = source.get("url").and_then(|url| site_url(url).ok());
        if let Some(found) = url {
            if site.as_ref().is_some_and(|site| *site != found) {
                return Ok(Err(
                    "El sitio de este asunto es distinto del sitio actual del proyecto.",
                ));
            }
            site.get_or_insert(found);
        }
        if key.is_none() {
            let task = source.some("task_id").map(to_text).unwrap_or_else(|| {
                let saved = row.get("source_key").map(to_text).unwrap_or_default();
                saved.get(5..).unwrap_or_default().to_owned()
            });
            let project = project.to_owned();
            let found = self.store.read(move |sql| {
                let query = "SELECT external_key,external_site FROM tasks WHERE project_id=$1 AND kind='jira' AND id=$2";
                let row = one(sql, query, &[project.as_str().into(), task.as_str().into()])?;
                Ok(row.map(|row| (text(&row, "external_key"), text(&row, "external_site"))))
            });
            let (external, external_site) = found.await?.unwrap_or_default();
            let moved = !external_site.is_empty()
                && site.as_ref().is_some_and(|site| *site != external_site);
            if moved {
                return Ok(Err("El sitio del ticket cambió."));
            }
            key = key_of(&external);
            if site.is_none() && !external_site.is_empty() {
                *site = Some(external_site);
            }
        }
        Ok(key.ok_or("El asunto guardado no identifica un ticket que se pueda consultar en Jira."))
    }

    async fn look(
        &self,
        asked: &Asked<'_>,
        tried: &mut Tried,
        cancel: &Cancel,
    ) -> Result<LiveEvidence> {
        let empty = |status, detail: &str| Ok(LiveEvidence::empty(status, detail, None));
        let project = asked.project;
        let scope = self.scope(project).await?;
        let mut site = scope.site.clone();
        tried.scope = Some((site.clone(), scope.private));
        if let Some(row) = asked.row {
            match self.case_ticket(project, row, &mut site).await? {
                Ok(key) => tried.keys = vec![key],
                Err(detail) => return empty(Status::Unavailable, detail),
            }
        }
        if let Some(key) = &scope.key {
            let own = |asked: &String| asked.split('-').next() == Some(key.as_str());
            if !tried.keys.iter().all(own) {
                tried.keys.retain(own);
                if tried.keys.is_empty() {
                    let detail = "La clave del ticket pertenece a otro proyecto de Jira.";
                    return empty(Status::Unavailable, detail);
                }
            }
        }
        let keys = tried.keys.clone();
        // Without a Jira project the query goes by the associated company, a named prospect or
        // the project title mentioned in Slack.
        let named = prospect(asked.text).map(|name| {
            super::trimmed(&name)
                .trim_end_matches(['.', '-'])
                .to_owned()
        });
        let named = named.filter(|name| !name.is_empty());
        let foreign = named.as_ref().is_some_and(|named| {
            ![scope.company.as_deref(), Some(scope.title.as_str())]
                .into_iter()
                .flatten()
                .any(|name| !name.is_empty() && words(name) == words(named))
        });
        let channel_client = captured(
            r"^(?:ext|cliente|client|empresa|prospecto|prospect)-(.+)$",
            "i",
            &asked.channel,
        );
        let project_named = includes_phrase(asked.text, &scope.title)
            || words(&asked.channel) == words(&scope.title);
        let company = if asked.row.is_some() {
            None
        } else if scope.key.is_none() {
            named
                .or_else(|| scope.company.clone())
                .or(channel_client)
                .or_else(|| project_named.then(|| scope.title.clone()))
        } else {
            named.filter(|_| keys.is_empty() && foreign)
        };
        let company = company.filter(|name| !name.is_empty());
        if scope.key.is_none() && keys.is_empty() && company.is_none() {
            let detail = "El proyecto no tiene una clave de Jira ni una empresa identificada para esta consulta.";
            return empty(Status::NotApplicable, detail);
        }
        tried.scope = Some((site.clone(), scope.private));
        let query = Query {
            key: scope.key.clone(),
            site,
            issues: keys.clone(),
            company: company.clone(),
        };
        let found = self.read(project, query, &scope, cancel).await?;
        let (remote, items) = (found.remote, found.issues);
        let missing: Vec<&str> = keys
            .iter()
            .filter(|key| !items.iter().any(|item| &item.issue.key == *key))
            .map(String::as_str)
            .collect();
        if found.outside && items.is_empty() {
            let detail =
                "La clave consultada está vinculada a otro proyecto del Hub en este sitio de Jira.";
            return Ok(LiveEvidence::empty(
                Status::NotApplicable,
                detail,
                Some(remote),
            ));
        }
        if !missing.is_empty() && items.is_empty() {
            let place = match &company {
                Some(company) => format!("la empresa {company}"),
                None => "este proyecto".to_owned(),
            };
            let detail = format!(
                "{} no figura en la consulta de Jira para {place} con esta cuenta. Puede faltar acceso o el ticket puede haber cambiado de proyecto o haberse eliminado.",
                missing.join(", ")
            );
            return Ok(LiveEvidence::empty(
                Status::NotVisible,
                detail,
                Some(remote),
            ));
        }
        let wanted: Vec<String> = terms(asked.question).iter().map(|t| words(t)).collect();
        let overview =
            keys.is_empty() && matches(r"\b(?:backlog|tickets|tareas|issues)\b", asked.question);
        let mut ranked: Vec<(usize, &LiveIssue)> = items
            .iter()
            .filter_map(|item| {
                let description = item.issue.description.as_deref().unwrap_or_default();
                let contents = words(&format!("{} {description}", item.issue.summary));
                let contents = format!(" {contents} ");
                let rank = wanted
                    .iter()
                    .filter(|term| contents.contains(&format!(" {term} ")))
                    .count();
                let listed = !keys.is_empty()
                    || company.is_some()
                    || rank > 0
                    || (overview && !closed(&item.issue));
                listed.then_some((rank, item))
            })
            .collect();
        ranked.sort_by(|(a_rank, a), (b_rank, b)| {
            let updated = |item: &LiveIssue| item.issue.updated.clone().unwrap_or_default();
            b_rank
                .cmp(a_rank)
                .then_with(|| updated(b).cmp(&updated(a)))
                .then_with(|| a.issue.key.cmp(&b.issue.key))
        });
        let shown: Vec<&LiveIssue> = ranked
            .into_iter()
            .take(MOST_EVIDENCE)
            .map(|r| r.1)
            .collect();
        let detail = if !missing.is_empty() {
            format!("Jira no mostró {} para esta cuenta.", missing.join(", "))
        } else if shown.is_empty() {
            "Jira no devolvió tickets relacionados en el alcance consultado.".to_owned()
        } else {
            "Estados consultados directamente en Jira por MCP.".to_owned()
        };
        let exact = items
            .first()
            .filter(|_| asked.row.is_some() && items.len() == 1);
        Ok(LiveEvidence {
            status: Status::Verified,
            detail,
            evidence: shown.iter().map(|item| issue_evidence(item)).collect(),
            remote: Some(remote && shown.iter().all(|item| item.remote)),
            resolved: exact.map(|item| closed(&item.issue)),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_name_announced_and_never_written_is_read_once() {
        let from = Instant::now();
        assert!(prospect(&format!("cliente{}x", " ".repeat(200_000))).is_none());
        assert!(from.elapsed() < Duration::from_secs(10));
        assert_eq!(prospect("cliente : Acme").as_deref(), Some("Acme"));
        assert_eq!(prospect("cliente= \"acme\"").as_deref(), Some("acme"));
    }
}
