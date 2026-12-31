//! The routes of the assistants and the life of their clock.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::assistants::{PORTFOLIO_POLICY, PROFILE, ROLE, TEXT_INPUT};
use hub_contracts::error::parse;
use hub_contracts::memory::id;
use hub_contracts::modules::{CONTRACT_TRACKING_MODULES, ModuleId};
use hub_contracts::schema::{Schema, array, coerced_number, number, object, one_of, string};
use hub_js::{JsValue, iso_string};
use hub_store::Param;
use serde_json::Value;
use tokio::sync::{OnceCell, RwLock};
use tokio::task::JoinHandle;

use super::agenda::ReadCalendar;
use super::attention::{Attention, Desk};
use super::chat::{Message, Overview};
use super::close_shadow::{CloseSources, Comparison, compare_close};
use super::inbox::{Listing, View, conversation, inbox, inbox_totals};
use super::jira::AssistantJira;
use super::model::AgentModel;
use super::notifications::{Enabled, NotificationQueue};
use super::notion::ContractTracker;
use super::notion_reader::NotionRead;
use super::portfolio::{Identities, Origins, read_policy};
use super::ports::{Accounts, AssistantDesk, TaskMirror};
use super::runtime::{ModelGaps, Outside, Parts, Resident, Wake};
use super::settings::{projects, save, set_policy};
use super::signals::Gh;
use super::slack::Slack;
use super::work::{Job, WorkQueue};
use crate::ai::QueryVectors;
use crate::connectors::http::Web;
use crate::data::object as entries;
use crate::error::{Error, Result};
use crate::module::{Access, Busy, Call, Module, Reply, Request, Response, Route};
use crate::projects::operations::Tracking;
use crate::projects::tasks::jira::JiraReader;
use crate::schedules::hours;
use crate::service::admission::{Admission, Work};
use crate::sql::{count, exists, jsons, one, write};
use crate::store::Store;

const INTERVAL: Duration = Duration::from_secs(45);
const PAUSED: &str = "El asistente está pausado";

/// The teams the assistants launched on their own.
pub trait ResidentTeams: Send + Sync {
    /// Closes the ones of a project, or all of them.
    fn close<'a>(&'a self, project: Option<&'a str>) -> Reply<'a, ()>;
}

/// What the assistants take from the rest of the service.
pub struct Surroundings {
    pub model: Arc<dyn AgentModel>,
    pub gaps: Arc<dyn ModelGaps>,
    pub web: Arc<dyn Web>,
    pub queries: Arc<QueryVectors>,
    pub jira_reader: Option<Arc<dyn JiraReader>>,
    pub notion: Option<Arc<dyn NotionRead>>,
    pub calendar: Option<Arc<dyn ReadCalendar>>,
    pub gh: Arc<dyn Gh>,
    pub origins: Origins,
    pub wake: Arc<dyn Wake>,
    pub teams: Arc<dyn ResidentTeams>,
    /// Its Jira guard also tells the account of the person.
    pub close: CloseSources,
}

const fn route(method: &'static str, path: &'static str) -> Route {
    Route::new(method, path, Access::Session)
}

/// 1.0.3 tells the text of a refusal, but of what fails with status 500 none reaches who asked.
pub(super) fn masked<T>(result: Result<T>) -> Result<T> {
    result.map_err(|error| match error {
        Error::Refused(refused) if refused.status == 500 => ContractError::internal().into(),
        other => other,
    })
}

const SETTINGS: &str = "/api/assistants/settings";
const SCAN: &str = "/api/assistants/scan";
const CHAT: &str = "/api/assistants/chat";
const WORK: &str = "/api/assistants/work";
const PROJECTS: &str = "/api/assistants/projects";
const PROJECT: &str = "/api/assistants/projects/:project";
const PROJECT_SCAN: &str = "/api/assistants/projects/:project/scan";
const INBOX: &str = "/api/assistants/inbox";
const DISMISS: &str = "/api/assistants/cases/dismiss";
const RESTORE: &str = "/api/assistants/cases/restore";
const CASE: &str = "/api/assistants/cases/:id";
const PROJECT_CHAT: &str = "/api/assistants/projects/:project/chat";
const APPROVE: &str = "/api/assistants/slack/:id/approve";
const NOTICES: &str = "/api/assistants/notices";
const CLAIM: &str = "/api/assistants/notices/claim";
const NOTICE: &str = "/api/assistants/notices/:id";
const SEEN: &str = "/api/assistants/notices/:id/seen";
const PROJECT_WORK: &str = "/api/assistants/work/:project";
const RETRY: &str = "/api/assistants/work/:project/:id/retry";
const SHADOW: &str = "/api/assistants/projects/:project/shadow";
const COMPARE: &str = "/api/assistants/automations/:project/close/compare";

static ROUTES: &[Route] = &[
    route("GET", SETTINGS),
    route("PUT", SETTINGS),
    route("POST", SCAN),
    route("GET", CHAT),
    route("POST", CHAT),
    route("GET", WORK),
    route("GET", PROJECTS),
    route("GET", PROJECT),
    route("PUT", PROJECT),
    route("POST", PROJECT_SCAN),
    route("GET", INBOX),
    route("POST", DISMISS),
    route("POST", RESTORE),
    route("GET", CASE),
    route("GET", PROJECT_CHAT),
    route("POST", PROJECT_CHAT),
    route("POST", APPROVE),
    route("GET", NOTICES),
    route("POST", CLAIM),
    route("GET", NOTICE),
    route("POST", SEEN),
    route("GET", PROJECT_WORK),
    route("POST", PROJECT_WORK),
    route("POST", RETRY),
    route("POST", SHADOW),
    route("POST", COMPARE),
];

fn revision() -> Schema {
    number().int().positive()
}

fn mode() -> Schema {
    one_of(&["chat", "rewrite"]).default("chat")
}

fn versioned(config: &Schema) -> Schema {
    object(vec![
        ("version", number().int().min(0)),
        ("config", config.clone()),
    ])
    .strict()
}

static PROJECT_PARAM: LazyLock<Schema> = LazyLock::new(|| object(vec![("project", id())]));
static CASE_PARAM: LazyLock<Schema> = LazyLock::new(|| object(vec![("id", id())]));
static WORK_PARAM: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("project", id()), ("id", id())]));
static POLICY_BODY: LazyLock<Schema> = LazyLock::new(|| versioned(&PORTFOLIO_POLICY));
static PROFILE_BODY: LazyLock<Schema> = LazyLock::new(|| versioned(&PROFILE));
static OVERVIEW_BODY: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("text", TEXT_INPUT.clone()),
        ("case_id", id().nullable().default(Value::Null)),
        ("work_id", id().optional()),
        ("mode", mode()),
        ("revision", revision().optional()),
    ])
    .strict()
});
static CHAT_BODY: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("text", TEXT_INPUT.clone()),
        ("case_id", id().nullable().default(Value::Null)),
        ("mode", mode()),
        ("revision", revision().optional()),
        ("request_id", id().optional()),
    ])
    .strict()
});
static CASE_IDS: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("ids", array(id()).min(1).max(300))]).strict());
static INBOX_QUERY: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project", id().optional()),
        (
            "state",
            one_of(&["attention", "history", "all"]).default("all"),
        ),
        ("limit", coerced_number().int().min(1).max(300).default(300)),
        ("offset", coerced_number().int().min(0).default(0)),
        ("q", string().trim().max(200).default("")),
    ])
});
static APPROVE_BODY: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("revision", revision())]).strict());
static CLAIM_BODY: LazyLock<Schema> = LazyLock::new(|| object(vec![("consumer", id())]).strict());
static SEEN_BODY: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("revision", revision()),
        ("delivery_id", id().optional()),
    ])
    .strict()
});
static TASK_BODY: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("role", ROLE.clone()),
        ("objective", TEXT_INPUT.clone()),
        ("request_id", id()),
    ])
    .strict()
});
static COMPARE_BODY: LazyLock<Schema> = LazyLock::new(|| {
    let synthesis = || hours::ANSWER.clone().nullable().default(Value::Null);
    let channels = one_of(&["hub_inbox", "app_window", "gmail_self", "slack_self"]);
    object(vec![
        ("current", synthesis()),
        ("proposed", synthesis()),
        ("delivery", array(channels).max(4).optional()),
    ])
    .strict()
});

fn sent(request: &Request, schema: &Schema) -> Result<Value> {
    let body = request.body.as_ref().map(JsValue::to_serde);
    Ok(parse(schema, body.as_ref())?)
}

fn params(request: &Request, schema: &Schema) -> Result<Value> {
    let params = request
        .params
        .iter()
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    Ok(parse(schema, Some(&Value::Object(params)))?)
}

fn given(input: &Value, key: &str) -> String {
    input[key].as_str().unwrap_or_default().to_owned()
}

fn optional(input: &Value, key: &str) -> Option<String> {
    input[key].as_str().map(str::to_owned)
}

fn whole(input: &Value, key: &str) -> f64 {
    input[key].as_f64().unwrap_or_default()
}

fn project_of(request: &Request) -> Result<String> {
    Ok(given(&params(request, &PROJECT_PARAM)?, "project"))
}

fn case_of(request: &Request) -> Result<String> {
    Ok(given(&params(request, &CASE_PARAM)?, "id"))
}

fn refused<T>(message: &str) -> Result<T> {
    Err(ContractError::new(409, message).into())
}

fn items(list: Vec<JsValue>) -> JsValue {
    entries([("items", JsValue::Array(list))])
}

struct Inner {
    store: Store,
    resident: Arc<Resident>,
    identities: Arc<dyn Identities>,
    teams: Arc<dyn ResidentTeams>,
    close: CloseSources,
    recovered: OnceCell<()>,
    closed: Arc<AtomicBool>,
    admission: Arc<Admission>,
    paused: AtomicBool,
    attending: AtomicBool,
    ticking: AtomicBool,
    running: AtomicUsize,
    /// Read by whatever runs; a stop writes it to wait for them.
    effects: RwLock<()>,
    clock: Mutex<Option<JoinHandle<()>>>,
}

/// Counts a request or a cycle while it runs.
struct Running<'a>(&'a AtomicUsize);

impl<'a> Running<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub struct Assistants {
    inner: Arc<Inner>,
}

impl Assistants {
    pub fn new(store: Store, admission: Arc<Admission>, surroundings: Surroundings) -> Self {
        let closed = Arc::new(AtomicBool::new(false));
        let (switches, done) = (store.context.switches.clone(), closed.clone());
        let enabled: Enabled = Arc::new(move |name: &str| {
            !done.load(Ordering::SeqCst)
                && ModuleId::parse(name).is_some_and(|module| switches.enabled(module))
        });
        let jira = Arc::new(AssistantJira::new(store.clone(), surroundings.jira_reader));
        let tracked = enabled.clone();
        let contracts = ContractTracker::new(
            store.clone(),
            surroundings.notion,
            Arc::new(move || {
                CONTRACT_TRACKING_MODULES
                    .into_iter()
                    .all(|module| tracked(module.as_str()))
            }),
        );
        let slack = Arc::new(Slack::new(store.clone(), surroundings.web.clone()));
        let desk: Arc<dyn Desk> = Arc::new(AssistantDesk {
            store: store.clone(),
            queries: surroundings.queries,
            slack: slack.clone(),
            jira: jira.clone(),
            contracts: contracts.clone(),
            enabled: enabled.clone(),
        });
        let identities: Arc<dyn Identities> = Arc::new(Accounts::new(
            store.clone(),
            slack,
            surroundings.web,
            surroundings.close.jira.clone(),
            enabled.clone(),
        ));
        let directory: PathBuf = store.context.directory.clone();
        let model = surroundings.model;
        let parts = Parts {
            attention: Arc::new(Attention::new(store.clone(), model.clone(), desk.clone())),
            work: Arc::new(WorkQueue::new(
                store.clone(),
                model.clone(),
                desk.clone(),
                directory,
            )),
            desk,
            model,
            jira,
            contracts,
            notifications: Arc::new(NotificationQueue::new(
                store.clone(),
                enabled.clone(),
                surroundings.calendar,
            )),
        };
        let outside = Outside {
            gaps: surroundings.gaps,
            mirror: Arc::new(TaskMirror {
                store: store.clone(),
            }),
            gh: surroundings.gh,
            identities: identities.clone(),
            origins: surroundings.origins,
            wake: surroundings.wake,
        };
        Self {
            inner: Arc::new(Inner {
                resident: Resident::new(store.clone(), enabled, parts, outside),
                store,
                identities,
                teams: surroundings.teams,
                close: surroundings.close,
                recovered: OnceCell::new(),
                closed,
                admission,
                paused: AtomicBool::new(false),
                attending: AtomicBool::new(false),
                ticking: AtomicBool::new(false),
                running: AtomicUsize::new(0),
                effects: RwLock::new(()),
                clock: Mutex::default(),
            }),
        }
    }

    fn enabled(&self, module: ModuleId) -> bool {
        self.inner.store.context.switches.enabled(module)
    }

    fn closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    fn available(&self) -> bool {
        self.enabled(ModuleId::Assistants)
            && self.enabled(ModuleId::Memory)
            && !self.inner.paused.load(Ordering::SeqCst)
            && !self.inner.admission.is_closed()
    }

    fn now(&self) -> i64 {
        self.inner.store.context.clock.now_ms()
    }

    fn iso(&self) -> String {
        iso_string(self.now()).unwrap_or_default()
    }

    fn jira_enabled(&self) -> bool {
        self.enabled(ModuleId::Connections) && self.enabled(ModuleId::Mcp)
    }

    /// The resident, once what a cut left halfway is back in order.
    async fn resident(&self) -> Result<&Arc<Resident>> {
        if !self.available() || self.closed() {
            return refused(PAUSED);
        }
        let resident = &self.inner.resident;
        let recover = || async {
            resident.parts.work.recover().await?;
            resident.parts.attention.recover().await
        };
        self.inner.recovered.get_or_try_init(recover).await?;
        Ok(resident)
    }

    /// The resident for what a stop waits for; an update that began turns it down.
    async fn working(&self) -> Result<&Arc<Resident>> {
        drop(self.inner.admission.enter(Work::Job)?);
        self.resident().await
    }

    fn clock(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        let clock = self.inner.clock.lock();
        clock.unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs a cycle apart from whoever asked, unless one is running.
    fn wake(&self) {
        if self.closed() || !self.available() || self.inner.ticking.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            {
                let _effect = this.inner.effects.read().await;
                let _running = Running::new(&this.inner.running);
                if let Ok(resident) = this.resident().await {
                    // Each scan records its own failure in its project.
                    let _ = resident.tick(false).await;
                }
            }
            this.inner.ticking.store(false, Ordering::SeqCst);
        });
    }

    fn begin(&self) {
        let on = self.enabled(ModuleId::Assistants) && self.enabled(ModuleId::Memory);
        let mut clock = self.clock();
        if self.closed() || !on || clock.is_some() {
            return;
        }
        let this = self.clone();
        *clock = Some(tokio::spawn(async move {
            let mut every = tokio::time::interval(INTERVAL);
            loop {
                every.tick().await;
                this.wake();
            }
        }));
    }

    fn halt_clock(&self) {
        if let Some(clock) = self.clock().take() {
            clock.abort();
        }
    }

    async fn stop(&self) {
        self.halt_clock();
        self.inner.resident.stop().await;
        drop(self.inner.effects.write().await);
    }

    async fn policy(&self) -> Result<JsValue> {
        let policy = self.inner.store.read(read_policy).await?;
        Ok(entries([
            ("version", JsValue::Number(policy.version)),
            ("config", JsValue::from(&policy.config)),
        ]))
    }

    async fn change_policy(&self, resident: &Resident, body: Value) -> Result<JsValue> {
        let (now, version) = (self.now(), whole(&body, "version"));
        let done = write(&self.inner.store.context.db, move |sql| {
            set_policy(sql, &body["config"], version, now)
        })
        .await?;
        if done.contracts {
            resident.parts.contracts.invalidate();
        }
        for project in &done.projects {
            resident.tracking_changed(project);
        }
        self.policy().await
    }

    async fn listed_projects(&self) -> Result<JsValue> {
        self.inner.store.read(projects).await
    }

    async fn conversation(&self, project: String, case: Option<String>) -> Result<JsValue> {
        let (now, jira) = (self.iso(), self.jira_enabled());
        write(&self.inner.store.context.db, move |sql| {
            conversation(sql, &project, case.as_deref(), &now, jira)
        })
        .await
    }

    /// `items`, `total` and `blocked` of the tasks of the live projects, or of one.
    async fn work(&self, project: Option<String>) -> Result<JsValue> {
        self.inner
            .store
            .read(move |sql| {
                let visible = "FROM assistant_work w JOIN entities e ON e.id=w.project_id
     WHERE coalesce(e.data->>'memory_state','')<>'archived' AND e.id NOT IN (SELECT project_id FROM archived_projects)";
                let (counts, listed, values): (String, String, Vec<Param>) = match &project {
                    Some(project) => (
                        "SELECT count(*) AS total,coalesce(sum(state='blocked'),0) AS blocked FROM assistant_work WHERE project_id=$1".to_owned(),
                        "SELECT * FROM assistant_work WHERE project_id=$1 ORDER BY updated_at DESC LIMIT 100".to_owned(),
                        vec![project.as_str().into()],
                    ),
                    None => (
                        format!("SELECT count(*) AS total,coalesce(sum(w.state='blocked'),0) AS blocked {visible}"),
                        format!("SELECT w.*,e.title AS project_title {visible} ORDER BY w.updated_at DESC,w.id LIMIT 200"),
                        Vec::new(),
                    ),
                };
                let row = one(sql, &counts, &values)?;
                let number = |name| JsValue::Number(count(row.as_ref(), name));
                Ok(entries([
                    ("items", jsons(&sql.query(&listed, &values)?)?),
                    ("total", number("total")),
                    ("blocked", number("blocked")),
                ]))
            })
            .await
    }

    async fn project_view(&self, resident: &Resident, project: String) -> Result<JsValue> {
        let settings = resident.settings(&project).await?;
        let connectors = if self.enabled(ModuleId::Connections) {
            let id = project.clone();
            self.inner
                .store
                .read(move |sql| {
                    let query = "SELECT id,name,config->'channel_ids' AS \"channels:json\" FROM connectors WHERE enabled AND provider='slack'
      AND (json_array_length(project_ids)=0 OR EXISTS(SELECT 1 FROM json_each(project_ids) WHERE value=$1)) ORDER BY name";
                    jsons(&sql.query(query, &[id.as_str().into()])?)
                })
                .await?
        } else {
            JsValue::Array(Vec::new())
        };
        let estimates = resident.parts.work.estimates(&project).await?;
        let mut view = settings.to_js();
        if let JsValue::Object(view) = &mut view {
            view.push(("connectors".into(), connectors));
            view.push(("estimates".into(), estimates));
        }
        Ok(view)
    }

    async fn save_project(&self, request: &Request) -> Result<JsValue> {
        let project = project_of(request)?;
        let body = sent(request, &PROFILE_BODY)?;
        let resident = self.working().await?;
        let (version, config) = (whole(&body, "version"), body["config"].clone());
        let identities = self.inner.identities.clone();
        let (mut saved, changed) =
            save(&self.inner.store, identities, &project, config, version).await?;
        if changed {
            resident.tracking_changed(&project);
        } else {
            saved = resident.settings(&project).await?;
        }
        if saved.config["active"] != true {
            self.inner.teams.close(Some(&project)).await?;
        }
        Ok(saved.to_js())
    }

    async fn listing(&self, request: &Request) -> Result<JsValue> {
        let query = request.query.to_serde();
        let query: Value = parse(&INBOX_QUERY, Some(&query))?;
        let resident = self.resident().await?;
        let weights = resident.weights().await?;
        let view = match query["state"].as_str() {
            Some("attention") => View::Attention,
            Some("history") => View::History,
            _ => View::All,
        };
        let (limit, offset) = (whole(&query, "limit"), whole(&query, "offset"));
        let (project, search) = (optional(&query, "project"), given(&query, "q"));
        let (now, jira) = (self.iso(), self.jira_enabled());
        self.inner
            .store
            .read(move |sql| {
                let listing = Listing {
                    project: project.as_deref(),
                    view,
                    search: &search,
                    now: &now,
                    jira,
                };
                let mut found = inbox(sql, &listing, weights, limit + 1.0, offset)?;
                let more = found.len() as f64 > limit;
                found.truncate(limit as usize);
                let mut answer = entries([
                    ("items", JsValue::Array(found)),
                    ("has_more", JsValue::Bool(more)),
                ]);
                if let (JsValue::Object(answer), JsValue::Object(totals)) =
                    (&mut answer, inbox_totals(sql, &listing)?)
                {
                    answer.extend(totals);
                }
                Ok(answer)
            })
            .await
    }

    async fn retry(&self, request: &Request) -> Result<JsValue> {
        let target = params(request, &WORK_PARAM)?;
        let resident = self.resident().await?;
        let (project, task) = (given(&target, "project"), given(&target, "id"));
        let found = resident.settings(&project).await?;
        let version = found.version;
        let queued = write(&self.inner.store.context.db, move |sql| {
            let query = "UPDATE assistant_work SET state='queued',updated_at=now() WHERE id=$1 AND project_id=$2 AND state='blocked' AND scope->>'version'=$3 RETURNING id";
            exists(sql, query, &[task.into(), project.into(), version.into()])
        })
        .await?;
        if !queued || found.config["active"] != true {
            return refused("La microtarea cambió");
        }
        Ok(entries([("queued", JsValue::Bool(true))]))
    }

    async fn compare(&self, request: &Request) -> Result<JsValue> {
        let project = project_of(request)?;
        let input = sent(request, &COMPARE_BODY)?;
        self.resident().await?.settings(&project).await?;
        let mut sources = self.inner.close.clone();
        if !self.enabled(ModuleId::Connections) {
            sources.jira = None;
        }
        let given = |key: &str| Some(input[key].clone()).filter(|value| !value.is_null());
        let delivery = input["delivery"].as_array().map(|channels| {
            let names = channels.iter().filter_map(Value::as_str);
            names.map(str::to_owned).collect()
        });
        let comparison = Comparison {
            current: given("current"),
            proposed: given("proposed"),
            delivery,
        };
        compare_close(&sources, &project, comparison).await
    }

    /// What a request that changes something does, waited for by a stop.
    async fn effect(&self, route: &'static Route, request: &Request) -> Result<JsValue> {
        match (route.method, route.path) {
            ("PUT", SETTINGS) => {
                let body = sent(request, &POLICY_BODY)?;
                let resident = self.working().await?;
                let result = self.change_policy(resident, body).await?;
                self.wake();
                Ok(result)
            }
            ("POST", SCAN) => {
                self.working().await?.scan_now().await?;
                Ok(entries([("items", self.listed_projects().await?)]))
            }
            ("POST", CHAT) => {
                let body = sent(request, &OVERVIEW_BODY)?;
                let rewrite = body["mode"] == "rewrite";
                if rewrite && (body["case_id"].is_null() || !self.enabled(ModuleId::Connections)) {
                    return refused("Elegí un asunto de Slack para ajustar su borrador");
                }
                let input = Overview {
                    text: given(&body, "text"),
                    case: optional(&body, "case_id"),
                    work: optional(&body, "work_id"),
                    rewrite,
                    revision: body["revision"].as_f64(),
                };
                self.working().await?.overview(Some(input)).await
            }
            ("PUT", PROJECT) => self.save_project(request).await,
            ("POST", PROJECT_SCAN) => {
                let project = project_of(request)?;
                let resident = self.working().await?;
                resident.scan(&project, true, false).await?;
                Ok(resident.settings(&project).await?.to_js())
            }
            ("POST", DISMISS | RESTORE) => {
                let body = sent(request, &CASE_IDS)?;
                let ids = body["ids"].as_array().into_iter().flatten();
                let ids = ids.filter_map(Value::as_str).map(str::to_owned).collect();
                let attention = &self.working().await?.parts.attention;
                let done = if route.path == DISMISS {
                    attention.dismiss(ids).await?
                } else {
                    attention.restore(ids).await?
                };
                let done = done.iter().map(|id| JsValue::String(id.as_str().into()));
                Ok(entries([("ids", JsValue::Array(done.collect()))]))
            }
            ("POST", PROJECT_CHAT) => {
                let project = project_of(request)?;
                let body = sent(request, &CHAT_BODY)?;
                let rewrite = body["mode"] == "rewrite";
                if rewrite && !self.enabled(ModuleId::Connections) {
                    return refused("Conexiones desactivadas");
                }
                let message = Message {
                    project,
                    case: optional(&body, "case_id"),
                    text: given(&body, "text"),
                    rewrite,
                    revision: body["revision"].as_f64(),
                    request: optional(&body, "request_id"),
                };
                self.working().await?.chat(message).await
            }
            ("POST", APPROVE) => {
                let case = case_of(request)?;
                let body = sent(request, &APPROVE_BODY)?;
                let resident = self.working().await?;
                let row = resident.parts.attention.get(&case).await?;
                let project = crate::data::string(row.get("project_id")).unwrap_or_default();
                let found = resident.settings(&project).await?;
                if found.config["active"] != true || !self.enabled(ModuleId::Connections) {
                    return refused("Slack está pausado");
                }
                let cancel = resident.signal(&project);
                let revision = whole(&body, "revision");
                let attention = &resident.parts.attention;
                attention
                    .approve(&case, revision, &found.config, found.version, &cancel)
                    .await
            }
            ("POST", PROJECT_WORK) => {
                let project = project_of(request)?;
                let body = sent(request, &TASK_BODY)?;
                let resident = self.working().await?;
                let found = resident.settings(&project).await?;
                if found.config["active"] != true {
                    return refused("El proyecto está pausado");
                }
                let key = format!("owner/{}", given(&body, "request_id"));
                let (role, objective) = (given(&body, "role"), given(&body, "objective"));
                let job = Job {
                    role: &role,
                    objective: &objective,
                    key: &key,
                    case_id: None,
                    child: false,
                };
                let cancel = resident.signal(&project);
                let work = &resident.parts.work;
                let queued = work.enqueue(&project, &found.config, found.version, job, &cancel);
                Ok(queued.await?.unwrap_or(JsValue::Null))
            }
            ("POST", RETRY) => self.retry(request).await,
            _ => Err(ContractError::internal().into()),
        }
    }

    async fn serve(&self, route: &'static Route, request: Request) -> Result<Response> {
        let answer = match (route.method, route.path) {
            ("GET", SETTINGS) => {
                self.resident().await?;
                self.policy().await?
            }
            ("GET", CHAT) => self.resident().await?.overview(None).await?,
            ("GET", WORK) => {
                self.resident().await?;
                self.work(None).await?
            }
            ("GET", PROJECTS) => {
                let resident = self.resident().await?;
                let listed = self.listed_projects().await?;
                let model = resident.model_status().await?;
                entries([("items", listed), ("model", JsValue::from(&model))])
            }
            ("GET", PROJECT) => {
                let project = project_of(&request)?;
                let resident = self.resident().await?;
                self.project_view(resident, project).await?
            }
            ("GET", INBOX) => self.listing(&request).await?,
            ("GET", CASE) => {
                let resident = self.resident().await?;
                let row = resident.parts.attention.get(&case_of(&request)?).await?;
                let part = |name| crate::data::string(row.get(name)).unwrap_or_default();
                self.conversation(part("project_id"), Some(part("id")))
                    .await?
            }
            ("GET", PROJECT_CHAT) => {
                let project = project_of(&request)?;
                self.resident().await?;
                self.conversation(project, None).await?
            }
            ("GET", NOTICES) => {
                let resident = self.resident().await?;
                items(resident.parts.notifications.next(None).await?)
            }
            ("POST", CLAIM) => {
                let body = sent(&request, &CLAIM_BODY)?;
                let resident = self.resident().await?;
                let consumer = optional(&body, "consumer");
                items(resident.parts.notifications.next(consumer).await?)
            }
            ("GET", NOTICE) => {
                let notice = case_of(&request)?;
                let resident = self.resident().await?;
                resident.parts.notifications.detail(notice).await?
            }
            ("POST", SEEN) => {
                let notice = case_of(&request)?;
                let body = sent(&request, &SEEN_BODY)?;
                let resident = self.resident().await?;
                let delivery = optional(&body, "delivery_id");
                let notifications = &resident.parts.notifications;
                notifications
                    .seen(notice, whole(&body, "revision"), delivery)
                    .await?;
                entries([("ok", JsValue::Bool(true))])
            }
            ("GET", PROJECT_WORK) => {
                let project = project_of(&request)?;
                self.resident().await?;
                self.work(Some(project)).await?
            }
            ("POST", SHADOW) => {
                let project = project_of(&request)?;
                let resident = self.resident().await?;
                let proposed = sent(&request, &PROFILE)?;
                resident.shadow(&project, proposed).await?
            }
            ("POST", COMPARE) => self.compare(&request).await?,
            _ => {
                let _effect = self.inner.effects.read().await;
                let _running = Running::new(&self.inner.running);
                self.effect(route, &request).await?
            }
        };
        Ok(Response::json(200, answer))
    }
}

impl Module for Assistants {
    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, _call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(masked(self.serve(route, request).await)?) })
    }

    fn start(&self) {
        self.inner.attending.store(true, Ordering::SeqCst);
        self.begin();
    }

    fn busy(&self) -> Reply<'_, Busy> {
        let work = self.inner.running.load(Ordering::SeqCst);
        Box::pin(async move { Ok(Busy { fleet: 0, work }) })
    }

    fn pause(&self) -> Reply<'_, ()> {
        Box::pin(async {
            self.inner.paused.store(true, Ordering::SeqCst);
            self.halt_clock();
            Ok(())
        })
    }

    fn resume(&self) -> Reply<'_, ()> {
        Box::pin(async {
            self.inner.paused.store(false, Ordering::SeqCst);
            if self.inner.attending.load(Ordering::SeqCst) {
                self.begin();
            }
            Ok(())
        })
    }

    fn modules_changed(&self, changed: ModuleId) -> Reply<'_, ()> {
        Box::pin(async move {
            let own = [
                ModuleId::Assistants,
                ModuleId::Memory,
                ModuleId::Agents,
                ModuleId::Mcp,
            ];
            let followed = [ModuleId::Connections, ModuleId::Skills];
            if !own.contains(&changed) && !followed.contains(&changed) {
                return Ok(());
            }
            self.stop().await;
            if own.contains(&changed) && !self.enabled(changed) {
                self.inner.teams.close(None).await?;
            }
            if self.inner.attending.load(Ordering::SeqCst) {
                self.begin();
            }
            Ok(())
        })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async {
            self.inner.closed.store(true, Ordering::SeqCst);
            self.stop().await;
            Ok(())
        })
    }
}

impl Tracking for Assistants {
    fn changed<'a>(&'a self, project: &'a str) -> Reply<'a, ()> {
        Box::pin(async move {
            self.inner.resident.tracking_changed(project);
            let id = project.to_owned();
            let query = "SELECT 1 FROM archived_projects WHERE project_id=$1";
            let found = self
                .inner
                .store
                .read(move |sql| exists(sql, query, &[id.into()]));
            if found.await.map_err(ContractError::from)? {
                self.inner.teams.close(Some(project)).await?;
            }
            self.wake();
            Ok(())
        })
    }
}
