//! The scan of the followed projects: what each source says, which cases it keeps and the work it
//! queues. One cycle runs at a time, and one scan per project.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use hub_contracts::ContractError;
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::{Param, Transaction};
use regress::Regex;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::agenda::proximity;
use super::attention::{Attention, Desk, Observation};
use super::clock::local_clock;
use super::jira::{AssistantJira, LiveIssue, assigned_to_owner, case_issue_key, issue_evidence};
use super::model::AgentModel;
use super::notifications::{Enabled, NotificationQueue};
use super::notion::{ContractTracker, contract_signals, with_contract_context};
use super::portfolio::{Identities, Origins, discover_bindings, enroll};
use super::project_model::{Gap, LOCAL_MODEL_REQUIRED, MODEL_REQUIRED, ProjectModel};
use super::settings::{Settings, bind, reconcile_homebrew, settings};
use super::signal::{Kind, Signal};
use super::signals::{Gh, project_signals, pull_requests};
use super::slack::SlackRead;
use super::work::{Job, WorkQueue};
use crate::cancel::{Cancel, CancelHandle};
use crate::data::{Data, head, list, string, to_text, truthy};
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::sql;
use crate::store::Store;

const JIRA_INTERVAL: i64 = 300_000;
const PULL_REQUEST_INTERVAL: i64 = 300_000;
const WORKERS: usize = 3;
const DAY_MS: i64 = 86_400_000;
const PAUSED: &str = "El asistente está pausado";

/// Why the model of a project cannot run.
pub trait ModelGaps: Send + Sync {
    fn gap<'a>(&'a self, project: &'a str) -> Reply<'a, Option<Gap>, Error>;
}

impl ModelGaps for ProjectModel {
    fn gap<'a>(&'a self, project: &'a str) -> Reply<'a, Option<Gap>, Error> {
        Box::pin(ProjectModel::gap(self, project))
    }
}

/// Keeps the tasks of the memory as Jira has them.
pub trait Mirror: Send + Sync {
    fn jira<'a>(&'a self, project: &'a str, issues: &'a [LiveIssue]) -> Reply<'a, (), Error>;
}

/// Holds the machine from sleeping while a followed project asks for it.
pub trait Wake: Send + Sync {
    fn keep(&self, awake: bool);
}

/// What the scan reads from outside the assistants.
pub struct Outside {
    pub gaps: Arc<dyn ModelGaps>,
    pub mirror: Arc<dyn Mirror>,
    pub gh: Arc<dyn Gh>,
    pub identities: Arc<dyn Identities>,
    pub origins: Origins,
    pub wake: Arc<dyn Wake>,
}

/// The parts of the assistants the scan drives.
pub struct Parts {
    pub desk: Arc<dyn Desk>,
    pub model: Arc<dyn AgentModel>,
    pub attention: Arc<Attention>,
    pub work: Arc<WorkQueue>,
    /// The one the desk reads through.
    pub jira: Arc<AssistantJira>,
    pub contracts: Arc<ContractTracker>,
    pub notifications: Arc<NotificationQueue>,
}

/// How a shared run ended, as each of the callers waiting for it receives it.
type Outcome = std::result::Result<(), ContractError>;
type Flight = watch::Receiver<Option<Outcome>>;

fn outcome(done: Result<()>) -> Outcome {
    done.map_err(|error| match error {
        Error::Refused(error) => error,
        other => ContractError::new(500, other.to_string()),
    })
}

async fn landed(mut flight: Flight) -> Result<()> {
    let ended = flight.wait_for(Option::is_some).await;
    let ended = ended.ok().and_then(|ended| ended.clone());
    ended
        .unwrap_or_else(|| Err(ContractError::internal()))
        .map_err(Error::from)
}

#[derive(Clone)]
struct Attempt {
    serial: u64,
    at: i64,
    error: Option<String>,
}

#[derive(Default)]
struct State {
    epoch: u64,
    serial: u64,
    controllers: HashMap<String, (CancelHandle, Cancel)>,
    scans: HashMap<String, (Flight, bool)>,
    cycle: Option<Flight>,
    attempts: HashMap<String, Attempt>,
    gaps: HashMap<String, Option<Gap>>,
}

pub struct Resident {
    pub(super) store: Store,
    pub(super) enabled: Enabled,
    pub(super) parts: Parts,
    outside: Outside,
    state: Mutex<State>,
}

/// One scan of a project.
struct Scan {
    project: String,
    /// The parsed profile and the version it was read at.
    profile: Value,
    version: f64,
    cancel: Cancel,
    now: i64,
    /// Whether the model may be asked now.
    infer: bool,
    collects_work: bool,
    errors: Vec<String>,
}

fn message(error: &Error) -> String {
    match error {
        Error::Refused(error) => error.message.clone(),
        other => other.to_string(),
    }
}

fn short(text: &str, units: usize) -> String {
    head(text, units).to_string_lossy()
}

fn aborted() -> Error {
    ContractError::new(500, "This operation was aborted").into()
}

fn still(cancel: &Cancel) -> Result<()> {
    match cancel.is_cancelled() {
        true => Err(aborted()),
        false => Ok(()),
    }
}

impl Scan {
    /// Keeps the failure of one source so that the others are still read.
    fn note(&mut self, done: Result<()>) -> Result<()> {
        if let Err(error) = done {
            still(&self.cancel)?;
            self.errors.push(short(&message(&error), 320));
        }
        Ok(())
    }
}

fn text(value: &JsValue, key: &str) -> String {
    value.get(key).map(to_text).unwrap_or_default()
}

fn keys(signals: &[Signal], kind: Kind) -> Vec<String> {
    let of_kind = signals.iter().filter(|s| s.kind == kind);
    of_kind.map(|s| s.key.clone()).collect()
}

fn flag(value: &Value) -> bool {
    value == &Value::Bool(true)
}

/// A reply of the owner that takes something on.
fn commits(reply: &str) -> bool {
    static PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::with_flags(
            r"\b(te (?:aviso|confirmo)|lo (?:reviso|miro)|me encargo|voy a|i(?:'ll| will) (?:check|send|confirm))\b",
            "iu",
        )
        .ok()
    });
    PATTERN.as_ref().is_some_and(|p| p.find(reply).is_some())
}

/// Closes, or explains, the open cases of tickets that this read of Jira no longer confirms.
#[allow(clippy::too_many_arguments)]
fn reconcile_jira(
    sql: &Transaction<'_>,
    project: &str,
    profile: &Value,
    version: f64,
    issues: Option<&[LiveIssue]>,
    signals: &[Signal],
    error: Option<&str>,
) -> Result<()> {
    let active: HashSet<&str> = signals
        .iter()
        .filter(|s| s.kind == Kind::Jira)
        .map(|s| s.key.as_str())
        .collect();
    let by_key: HashMap<&str, &LiveIssue> = issues
        .into_iter()
        .flatten()
        .map(|live| (live.issue.key.as_str(), live))
        .collect();
    let scoped = [project.into(), Param::Number(version)];
    if issues.is_none() {
        sql.query(
            "DELETE FROM assistant_source_cursors WHERE project_id=$1 AND source_key='jira/verified'
        AND EXISTS(SELECT 1 FROM assistant_profiles WHERE project_id=$1 AND version=$2)",
            &scoped,
        )?;
    }
    let [project_id, at] = scoped;
    let rows = sql.query(
        "SELECT c.* FROM assistant_cases c JOIN assistant_profiles p ON p.project_id=c.project_id
        WHERE c.project_id=$1 AND p.version=$2 AND c.kind='jira' AND (c.state='open' OR
          ($3=1 AND c.state='closed' AND c.source->>'owner_dismissed'=1))",
        &[project_id, at, issues.is_some().into()],
    )?;
    for row in &rows {
        let row = sql::json(row)?;
        let source = Data::new(row.get("source"));
        let candidate = case_issue_key(&row).and_then(|key| by_key.get(key.as_str()).copied());
        let url = source.get("url").map(to_text).unwrap_or_default();
        let site = browse_site(&url);
        let issue = candidate
            .filter(|live| site.is_none_or(|site| live.issue.site.as_deref() == Some(site)));
        let mine = profile["jira_assignee_scope"] == "mine";
        let outside = issue.is_some_and(|live| mine && !assigned_to_owner(profile, live));
        let dismissed = source.truthy("owner_dismissed");
        let id = sql::param(row.get("id"));
        if active.contains(text(&row, "source_key").as_str()) || (outside && dismissed) {
            // Older cases have no account: their ownership is confirmed without reopening them.
            if let Some(live) = issue {
                let account = live.issue.assignee_account_id.as_deref();
                if source.string("assignee_account_id").as_deref() != account {
                    sql.query(
                        "UPDATE assistant_cases SET source=json_set(source,'$.assignee_account_id',$2) WHERE id=$1",
                        &[id, account.map_or(Param::Null, Into::into)],
                    )?;
                }
            }
            continue;
        }
        let status = match issues {
            None => "unavailable",
            Some(_) if outside => "out_of_scope",
            Some(_) if issue.is_some() => "verified",
            Some(_) => "not_visible",
        };
        let reason = match (issues, issue) {
            (None, _) => error
                .filter(|e| !e.is_empty())
                .unwrap_or("Jira sin confirmar. El proyecto no tiene una clave de Jira vinculada.")
                .to_owned(),
            _ if outside => {
                "El asistente sigue solo las tareas asignadas a tu cuenta de Jira.".to_owned()
            }
            (_, Some(live)) => format!(
                "Jira indica «{}». La lectura actual no confirmó el motivo del aviso anterior.",
                live.issue.status
            ),
            _ => "El ticket ya no figura entre los resultados visibles de Jira para este proyecto."
                .to_owned(),
        };
        if source.string("jira_verification").as_deref() == Some(status)
            && text(&row, "reason") == reason
        {
            continue;
        }
        let evidence = JsValue::Array(issue.map(issue_evidence).into_iter().collect());
        let account = issue.and_then(|live| live.issue.assignee_account_id.as_deref());
        sql.query(
            "UPDATE assistant_cases SET state=$2,score=0,reason=$3,draft=NULL,evidence=$4,revision=revision+1,
          fingerprint=CASE WHEN $5='out_of_scope' THEN fingerprint ELSE '' END,
          source=json_set(json_remove(source,'$.refresh','$.owner_dismissed','$.text','$.status','$.due_at','$.downstream','$.priority','$.owned','$.assignee','$.query'),'$.jira_verification',$5,'$.assignee_account_id',$7),
          updated_at=now() WHERE id=$1 AND revision=$6",
            &[
                id,
                if issues.is_some() { "closed" } else { "open" }.into(),
                reason.into(),
                Param::Json(evidence),
                status.into(),
                sql::param(row.get("revision")),
                account.map_or(Param::Null, Into::into),
            ],
        )?;
    }
    Ok(())
}

/// The site of a `…/browse/KEY` address.
fn browse_site(url: &str) -> Option<&str> {
    static PATTERN: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^(https:\/\/[^/]+)\/browse\/", "i").ok());
    let found = PATTERN.as_ref()?.find(url)?;
    url.get(found.group(1)?)
}

impl Resident {
    pub fn new(store: Store, enabled: Enabled, parts: Parts, outside: Outside) -> Arc<Self> {
        Arc::new(Self {
            store,
            enabled,
            parts,
            outside,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn on(&self) -> bool {
        (self.enabled)("assistants") && (self.enabled)("memory")
    }

    pub(super) fn now(&self) -> i64 {
        self.store.context.clock.now_ms()
    }

    pub async fn settings(&self, project: &str) -> Result<Settings> {
        let project = project.to_owned();
        sql::write(&self.store.context.db, move |sql| settings(sql, &project)).await
    }

    /// Stops what runs for a project whose profile changed.
    pub fn tracking_changed(&self, project: &str) {
        let controller = {
            let mut state = self.state();
            state.attempts.remove(project);
            state.controllers.remove(project)
        };
        self.parts.contracts.clear_progress(project);
        if let Some((handle, _)) = controller {
            handle.cancel();
        }
    }

    /// The signal that stops what runs for a project.
    pub fn signal(&self, project: &str) -> Cancel {
        let mut state = self.state();
        let pair = state.controllers.entry(project.to_owned());
        pair.or_insert_with(Cancel::pair).1.clone()
    }

    pub async fn stop(&self) {
        let (controllers, mut flights) = {
            let mut state = self.state();
            state.epoch += 1;
            state.attempts.clear();
            let controllers: Vec<_> = state.controllers.drain().collect();
            let flights: Vec<Flight> = state.scans.values().map(|(f, _)| f.clone()).collect();
            (controllers, flights)
        };
        self.parts.contracts.invalidate();
        for (_, (handle, _)) in controllers {
            handle.cancel();
        }
        self.outside.wake.keep(false);
        for flight in flights.drain(..) {
            let _ = landed(flight).await;
        }
    }

    fn epoch(&self) -> u64 {
        self.state().epoch
    }

    fn halted(&self, epoch: u64) -> bool {
        epoch != self.epoch() || !self.on()
    }

    /// Runs a cycle, or waits for the one that is running.
    pub async fn tick(self: &Arc<Self>, force: bool) -> Result<()> {
        let flight = {
            let mut state = self.state();
            match &state.cycle {
                Some(running) if running.borrow().is_none() => running.clone(),
                _ => {
                    let (sender, flight) = watch::channel(None);
                    state.cycle = Some(flight.clone());
                    let (this, epoch) = (self.clone(), state.epoch);
                    tokio::spawn(async move {
                        let done = this.scan_portfolio(epoch, force).await;
                        sender.send_replace(Some(outcome(done)));
                    });
                    flight
                }
            }
        };
        landed(flight).await
    }

    /// A cycle that started before this request, followed by a forced one.
    pub async fn scan_now(self: &Arc<Self>) -> Result<()> {
        let running = self.state().cycle.clone();
        if let Some(flight) = running {
            landed(flight).await?;
        }
        self.tick(true).await
    }

    async fn scan_portfolio(self: &Arc<Self>, epoch: u64, force: bool) -> Result<()> {
        if self.halted(epoch) {
            return Ok(());
        }
        let db = &self.store.context.db;
        sql::write(db, |sql| enroll(sql, None)).await?;
        for project in reconcile_homebrew(&self.store).await? {
            self.tracking_changed(&project);
        }
        let bindings = discover_bindings(
            &self.store,
            self.outside.identities.as_ref(),
            &self.outside.origins,
            (self.enabled)("connections"),
        )
        .await?;
        for binding in bindings {
            if self.halted(epoch) {
                return Ok(());
            }
            let project = binding.project.clone();
            if sql::write(db, move |sql| bind(sql, &binding)).await? {
                self.tracking_changed(&project);
            }
        }
        let query = "SELECT p.project_id,p.config,coalesce((SELECT max(c.score) FROM assistant_cases c WHERE c.project_id=p.project_id AND c.state='open'),0) AS urgency FROM assistant_profiles p JOIN entities e ON e.id=p.project_id
      WHERE p.config->>'active'=1 AND coalesce(e.data->>'memory_state','')<>'archived' AND e.id NOT IN (SELECT project_id FROM archived_projects) ORDER BY p.last_scan,p.project_id";
        let active = self
            .store
            .read(move |sql| {
                let rows = sql.query(query, &[])?;
                rows.iter().map(sql::json).collect::<Result<Vec<_>>>()
            })
            .await?;
        if self.halted(epoch) {
            return Ok(());
        }
        let awake = active.iter().any(|row| {
            let config = row.get("config");
            truthy(config.and_then(|config| config.get("keep_awake")))
        });
        self.outside.wake.keep(awake);
        if active.is_empty() {
            return Ok(());
        }
        // Each scan reports on its own what the contracts could not verify.
        let _ = self.parts.contracts.refresh(force).await?;
        let agenda = self.parts.notifications.agenda(self.now()).await?;
        let mut ordered: Vec<(f64, String)> = active
            .iter()
            .map(|row| {
                let project = text(row, "project_id");
                let urgency = match row.get("urgency") {
                    Some(JsValue::Number(urgency)) => *urgency,
                    _ => 0.0,
                };
                let priority = urgency * 10.0 + proximity(agenda.upcoming.get(&project));
                (priority, project)
            })
            .collect();
        ordered.sort_by(|a, b| b.0.total_cmp(&a.0));
        let workers = WORKERS.min(ordered.len());
        let waiting: VecDeque<String> = ordered.into_iter().map(|(_, project)| project).collect();
        let waiting = Arc::new(Mutex::new(waiting));
        let mut running = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (this, waiting) = (self.clone(), waiting.clone());
            running.push(tokio::spawn(async move {
                loop {
                    let next = waiting
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .pop_front();
                    let Some(project) = next else {
                        return Ok(());
                    };
                    if this.halted(epoch) {
                        return Ok(());
                    }
                    if let Err(error) = this.scan(&project, force, true).await {
                        this.keep_error(&project, &message(&error)).await?;
                    }
                }
            }));
        }
        let mut done: Result<()> = Ok(());
        for worker in running {
            let ended = worker
                .await
                .unwrap_or_else(|_| Err(ContractError::internal().into()));
            done = done.and(ended);
        }
        done
    }

    async fn keep_error(&self, project: &str, error: &str) -> Result<()> {
        let params: [Param; 2] = [project.into(), short(error, 320).into()];
        sql::write(&self.store.context.db, move |sql| {
            sql.query(
                "UPDATE assistant_profiles SET last_error=$2 WHERE project_id=$1",
                &params,
            )?;
            Ok(())
        })
        .await
    }

    /// Scans a project. A forced request joins a forced scan, and follows one that was not.
    pub fn scan<'a>(
        self: &'a Arc<Self>,
        project: &'a str,
        force: bool,
        contracts_checked: bool,
    ) -> Reply<'a, (), Error> {
        Box::pin(async move {
            let (flight, then) = {
                let mut state = self.state();
                match state.scans.get(project) {
                    Some((running, forced)) => {
                        let then = (force && !forced).then(|| {
                            let serial = state.attempts.get(project).map(|a| a.serial);
                            (serial, state.epoch)
                        });
                        (running.clone(), then)
                    }
                    None => {
                        let (sender, flight) = watch::channel(None);
                        state
                            .scans
                            .insert(project.to_owned(), (flight.clone(), force));
                        let (this, project) = (self.clone(), project.to_owned());
                        tokio::spawn(async move {
                            let done = this.scan_once(&project, force, contracts_checked).await;
                            this.state().scans.remove(&project);
                            sender.send_replace(Some(outcome(done)));
                        });
                        (flight, None)
                    }
                }
            };
            landed(flight).await?;
            let Some((serial, epoch)) = then else {
                return Ok(());
            };
            if !self.on() || self.epoch() != epoch {
                return Err(ContractError::new(409, PAUSED).into());
            }
            // The scan that ran may have read Jira already.
            let now = self.state().attempts.get(project).map(|a| a.serial);
            match now == serial {
                true => self.scan(project, true, false).await,
                false => Ok(()),
            }
        })
    }

    async fn run_sql(&self, query: &'static str, params: Vec<Param>) -> Result<Vec<JsValue>> {
        sql::write(&self.store.context.db, move |sql| {
            let rows = sql.query(query, &params)?;
            rows.iter().map(sql::json).collect()
        })
        .await
    }

    fn advance(&self, scan: &Scan, key: &str) -> Reply<'_, (), Error> {
        let params = vec![
            scan.project.as_str().into(),
            key.into(),
            iso_string(scan.now).unwrap_or_default().into(),
            Param::Number(scan.version),
        ];
        let query = "INSERT INTO assistant_source_cursors(project_id,source_key,scanned_at)
      SELECT $1,$2,$3 WHERE EXISTS(SELECT 1 FROM assistant_profiles WHERE project_id=$1 AND version=$4)
      ON CONFLICT(project_id,source_key) DO UPDATE SET scanned_at=excluded.scanned_at";
        Box::pin(async move { self.run_sql(query, params).await.map(drop) })
    }

    fn close_missing(
        &self,
        scan: &Scan,
        kind: &str,
        keys: Vec<String>,
        repo: Option<&str>,
    ) -> Reply<'_, (), Error> {
        let params = vec![
            scan.project.as_str().into(),
            kind.into(),
            list(&keys),
            repo.map_or(Param::Null, Into::into),
        ];
        let query = "UPDATE assistant_cases SET state='closed',draft=NULL,revision=revision+1,fingerprint=CASE WHEN kind='contract' THEN '' ELSE fingerprint END,source=json_remove(source,'$.refresh'),updated_at=now() WHERE project_id=$1 AND kind=$2 AND state='open'
        AND source_key NOT IN (SELECT value FROM json_each($3)) AND ($4 IS NULL OR source->>'repo'=$4)";
        Box::pin(async move { self.run_sql(query, params).await.map(drop) })
    }

    /// Observes a signal and queues the follow up of a case that reaches the threshold.
    async fn record(&self, scan: &Scan, signal: &Signal, thread: Option<&SlackRead>) -> Result<()> {
        let observed = self
            .parts
            .attention
            .observe(
                Observation {
                    project: &scan.project,
                    profile: &scan.profile,
                    version: scan.version,
                    signal,
                    thread,
                    instruction: None,
                    defer: signal.kind == Kind::Slack && !scan.infer,
                    expected: None,
                },
                &scan.cancel,
            )
            .await?;
        if !scan.collects_work {
            return Ok(());
        }
        let threshold = scan.profile["threshold"].as_f64().unwrap_or_default();
        let row = match observed {
            Some(row) => Some(row),
            None => {
                let params = vec![
                    scan.project.as_str().into(),
                    signal.key.as_str().into(),
                    signal.fingerprint.as_str().into(),
                    Param::Number(threshold),
                ];
                let query = "SELECT * FROM assistant_cases WHERE project_id=$1 AND source_key=$2 AND fingerprint=$3 AND state='open' AND score>=$4";
                self.run_sql(query, params).await?.into_iter().next()
            }
        };
        let Some(row) = row else { return Ok(()) };
        let score = match row.get("score") {
            Some(JsValue::Number(score)) => *score,
            _ => 0.0,
        };
        if text(&row, "state") != "open" || score < threshold {
            return Ok(());
        }
        let role = match signal.kind {
            Kind::Slack => "secretary",
            _ => "pm",
        };
        let key = format!("attention/{}/{}", signal.key, signal.fingerprint);
        let objective = format!(
            "Prepará el seguimiento de {}. {}",
            signal.title,
            text(&row, "reason")
        );
        let case = text(&row, "id");
        let job = Job {
            role,
            objective: &objective,
            key: &key,
            case_id: Some(&case),
            child: false,
        };
        self.parts
            .work
            .enqueue(
                &scan.project,
                &scan.profile,
                scan.version,
                job,
                &scan.cancel,
            )
            .await?;
        Ok(())
    }

    /// The tickets of the project, read at most every five minutes unless forced.
    async fn read_jira(
        &self,
        scan: &mut Scan,
        force: bool,
    ) -> Result<Option<Option<Vec<LiveIssue>>>> {
        let last = self.state().attempts.get(&scan.project).cloned();
        let due = force
            || last
                .as_ref()
                .is_none_or(|last| scan.now - last.at >= JIRA_INTERVAL);
        if !due {
            scan.errors.extend(last.and_then(|last| last.error));
            return Ok(None);
        }
        let mut error = None;
        let read = async {
            let issues = self
                .parts
                .jira
                .project_issues(&scan.project, &scan.cancel)
                .await?;
            if let Some(found) = issues.as_deref().filter(|found| !found.is_empty()) {
                self.outside.mirror.jira(&scan.project, found).await?;
            }
            Ok::<_, Error>(issues)
        };
        let issues = match read.await {
            Ok(issues) => {
                let unknown = scan.profile["jira_assignee_scope"] == "mine"
                    && !truthy(Some(&JsValue::from(&scan.profile["jira_owner"])));
                if issues.is_some() && unknown {
                    error = Some("No se pudo identificar tu cuenta de Jira para revisar las tareas asignadas a vos.".to_owned());
                    None
                } else {
                    issues
                }
            }
            Err(failed) => {
                still(&scan.cancel)?;
                let detail = short(&message(&failed), 240);
                error = Some(format!("Jira sin confirmar · {detail}"));
                None
            }
        };
        {
            let mut state = self.state();
            state.serial += 1;
            let attempt = Attempt {
                serial: state.serial,
                at: scan.now,
                error: error.clone(),
            };
            state.attempts.insert(scan.project.clone(), attempt);
        }
        scan.errors.extend(error);
        Ok(Some(issues))
    }

    fn scan_once<'a>(
        &'a self,
        project: &'a str,
        force: bool,
        contracts_checked: bool,
    ) -> Reply<'a, (), Error> {
        Box::pin(self.read_sources(project, force, contracts_checked))
    }

    async fn read_sources(
        &self,
        project: &str,
        force: bool,
        contracts_checked: bool,
    ) -> Result<()> {
        let found = self.settings(project).await?;
        let profile = found.config;
        if !self.on() || !flag(&profile["active"]) {
            return Err(ContractError::new(409, PAUSED).into());
        }
        let cancel = self.signal(project);
        let now = self.now();
        let clock = local_clock(&profile, now).ok_or_else(ContractError::internal)?;
        let infer = clock.working || truthy(Some(&JsValue::from(&profile["night_work"])));
        // Without a model that can read the project, its automatic tasks would only pile up blocked.
        let gap = self.outside.gaps.gap(project).await?;
        self.state().gaps.insert(project.to_owned(), gap);
        let mut scan = Scan {
            project: project.to_owned(),
            profile,
            version: found.version,
            cancel,
            now,
            infer,
            collects_work: gap.is_none() && (self.enabled)("agents"),
            errors: Vec::new(),
        };
        if gap.is_some() {
            let params = vec![
                project.into(),
                MODEL_REQUIRED.into(),
                LOCAL_MODEL_REQUIRED.into(),
            ];
            let query = "UPDATE assistant_work SET state='cancelled',lease_pid=NULL,updated_at=now() WHERE project_id=$1 AND state='blocked'
        AND result->>'summary' IN ($2,$3) AND (request_key LIKE 'attention/%' OR request_key LIKE 'followup/%' OR request_key LIKE 'child/%')";
            self.run_sql(query, params).await?;
        }
        let rows = self
            .run_sql(
                "SELECT source_key,scanned_at FROM assistant_source_cursors WHERE project_id=$1",
                vec![project.into()],
            )
            .await?;
        let cursors: HashMap<String, i64> = rows
            .iter()
            .filter_map(|row| {
                let at = parse_date(&text(row, "scanned_at"))?;
                Some((text(row, "source_key"), at))
            })
            .collect();

        let issues = self.read_jira(&mut scan, force).await?;
        let read_jira = issues.is_some();
        let issues = issues.flatten();
        let contract_error = self
            .parts
            .contracts
            .refresh(force && !contracts_checked)
            .await?;
        if !contract_error.is_empty() {
            scan.errors.push(contract_error.clone());
        }
        let contracts = self.parts.contracts.project(project).await?;
        if read_jira {
            let known = issues.as_deref().filter(|_| !contracts.items.is_empty());
            self.parts
                .contracts
                .record_progress(project, &scan.profile, known);
        }
        let today = local_clock(&scan.profile, now)
            .ok_or_else(ContractError::internal)?
            .date;
        let (target, config) = (scan.project.clone(), scan.profile.clone());
        let found = issues.clone().unwrap_or_default();
        let current = self
            .store
            .read(move |sql| project_signals(sql, &target, &config, now, &found))
            .await?;
        let mut current: Vec<Signal> = current
            .into_iter()
            .map(|s| with_contract_context(s, &contracts.items, &today, contracts.remote))
            .collect();
        current.extend(contract_signals(&contracts.items, &today, contracts.remote));
        still(&scan.cancel)?;
        if read_jira {
            let error = self
                .state()
                .attempts
                .get(project)
                .and_then(|a| a.error.clone());
            let (target, config, version) =
                (scan.project.clone(), scan.profile.clone(), scan.version);
            let (issues, signals) = (issues.clone(), current.clone());
            sql::write(&self.store.context.db, move |sql| {
                reconcile_jira(
                    sql,
                    &target,
                    &config,
                    version,
                    issues.as_deref(),
                    &signals,
                    error.as_deref(),
                )
            })
            .await?;
        }
        let meetings = keys(&current, Kind::Meeting);
        self.close_missing(&scan, "meeting", meetings, None).await?;
        if contract_error.is_empty() && self.parts.contracts.enabled() {
            let dated = keys(&current, Kind::Contract);
            self.close_missing(&scan, "contract", dated, None).await?;
        }
        if (self.enabled)("connections") {
            let repos = Data::new(Some(&JsValue::from(&scan.profile))).strings("github_repos");
            for repo in repos {
                let read: Reply<'_, (), Error> = Box::pin(async {
                    let last = cursors.get(&format!("gh/{repo}")).copied().unwrap_or(0);
                    if now - last < PULL_REQUEST_INTERVAL {
                        return Ok(());
                    }
                    let gh = self.outside.gh.as_ref();
                    let items = pull_requests(&repo, gh, &scan.cancel).await?;
                    let found = keys(&items, Kind::Pr);
                    self.close_missing(&scan, "pr", found, Some(&repo)).await?;
                    current.extend(items);
                    self.advance(&scan, &format!("gh/{repo}")).await
                });
                let done = read.await;
                scan.note(done)?;
            }
        }
        for signal in &current {
            let done = self.record(&scan, signal, None).await;
            scan.note(done)?;
        }
        if read_jira && issues.is_some() {
            self.advance(&scan, "jira/verified").await?;
        }
        if (self.enabled)("connections") {
            let watches = scan.profile["slack"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for watch in watches {
                let done = self.follow(&mut scan, &watch, &cursors).await;
                scan.note(done)?;
            }
        }
        if scan.infer && (self.enabled)("agents") && gap.is_none() {
            let done = self
                .parts
                .work
                .next(project, &scan.profile, scan.version, &scan.cancel)
                .await;
            scan.note(done)?;
        }
        still(&scan.cancel)?;
        let errors = short(&scan.errors.join(" · "), 1000);
        let params = vec![
            project.into(),
            iso_string(now).unwrap_or_default().into(),
            match errors.is_empty() {
                true => Param::Null,
                false => errors.into(),
            },
            Param::Number(scan.version),
        ];
        let query = "UPDATE assistant_profiles SET last_scan=$2,last_error=$3 WHERE project_id=$1 AND version=$4";
        self.run_sql(query, params).await.map(drop)
    }

    /// The threads of one watched channel: the ones with open cases, the imported and the recent.
    async fn follow(
        &self,
        scan: &mut Scan,
        watch: &Value,
        cursors: &HashMap<String, i64>,
    ) -> Result<()> {
        let word = |key: &str| watch[key].as_str().unwrap_or_default().to_owned();
        let (team, channel, connector) = (word("team"), word("channel"), word("connector_id"));
        let key = ["slack", &team, &channel, &connector].join("/");
        let before = scan.errors.len();
        let mut access = self
            .parts
            .desk
            .channel(&scan.project, watch, &scan.cancel)
            .await?;
        let tracked = self
            .run_sql(
                "SELECT source->>'root' AS ts FROM assistant_cases WHERE project_id=$1 AND kind='slack' AND source->>'channel'=$2 AND (state IN ('open','uncertain','sending') OR source->>'archive_recheck'=1)",
                vec![scan.project.as_str().into(), channel.as_str().into()],
            )
            .await?;
        let delay = scan.profile["delay_minutes"].as_f64().unwrap_or_default();
        let since = match cursors.get(&key).copied() {
            Some(last) if last != 0 => {
                (last - 120_000).min(scan.now - (delay * 60_000.0) as i64 - 120_000)
            }
            _ => scan.now - DAY_MS,
        };
        let imported = self
            .run_sql(
                "SELECT e.data->>'thread_ts' AS ts FROM sources s JOIN entities e ON e.id=s.entity_id WHERE s.connector_id=$1 AND s.status='active'
        AND e.data->>'channel'=$2 AND julianday(e.updated_at)>=julianday($3)",
                vec![
                    connector.as_str().into(),
                    channel.as_str().into(),
                    iso_string(since).unwrap_or_default().into(),
                ],
            )
            .await?;
        let listed = access.roots(since).await?;
        let mut seen = HashSet::new();
        let roots: Vec<String> = tracked
            .iter()
            .chain(&imported)
            .filter_map(|row| string(row.get("ts")))
            .chain(listed)
            .filter(|root| seen.insert(root.clone()))
            .collect();
        for root in roots {
            let case = ["slack", &team, &channel, &root].join("/");
            let read: Reply<'_, (), Error> = Box::pin(async {
                let thread = match access.thread(&root, false).await {
                    Ok(thread) => thread,
                    Err(Error::Refused(error)) if error.status == 404 => {
                        let query = "UPDATE assistant_cases SET state='closed',draft=NULL,source=json_remove(source,'$.archive_recheck'),revision=revision+1 WHERE project_id=$1 AND source_key=$2 AND (state='open' OR source->>'archive_recheck'=1)";
                        let params = vec![scan.project.as_str().into(), case.as_str().into()];
                        return self.run_sql(query, params).await.map(drop);
                    }
                    Err(error) => return Err(error),
                };
                self.parts
                    .attention
                    .settle(&scan.project, watch, &root, &thread)
                    .await?;
                if thread.handled {
                    let query =
                        "UPDATE assistant_cases SET source=json_remove(source,'$.archive_recheck')
                WHERE project_id=$1 AND source_key=$2 AND source->>'archive_recheck'=1";
                    let params = vec![scan.project.as_str().into(), case.as_str().into()];
                    self.run_sql(query, params).await?;
                }
                if thread.handled && scan.collects_work {
                    self.follow_up(scan, watch, &case, &thread).await?;
                }
                if let Some(signal) = &thread.signal {
                    self.record(scan, signal, Some(&thread)).await?;
                }
                Ok(())
            });
            let done = read.await;
            scan.note(done)?;
        }
        if scan.errors.len() == before {
            self.advance(scan, &key).await?;
        }
        Ok(())
    }

    /// Queues the follow up of something the owner said they would do.
    async fn follow_up(
        &self,
        scan: &Scan,
        watch: &Value,
        case: &str,
        thread: &SlackRead,
    ) -> Result<()> {
        let Some(own) = thread.messages.last() else {
            return Ok(());
        };
        let said = text(own, "text");
        let owner = string(own.get("user")).as_deref() == watch["owner"].as_str();
        if !owner || !truthy(own.get("text")) || !commits(&said) {
            return Ok(());
        }
        let params = vec![scan.project.as_str().into(), case.into()];
        let query = "SELECT id,title FROM assistant_cases WHERE project_id=$1 AND source_key=$2";
        let Some(row) = self.run_sql(query, params).await?.into_iter().next() else {
            return Ok(());
        };
        let word = |key: &str| watch[key].as_str().unwrap_or_default();
        let objective = format!(
            "Seguimiento de tu compromiso en {} sobre {}\n{said}",
            word("channel"),
            text(&row, "title")
        );
        let key = format!(
            "followup/{}/{}/{}",
            word("team"),
            word("channel"),
            text(own, "ts")
        );
        let id = text(&row, "id");
        let job = Job {
            role: "pm",
            objective: &objective,
            key: &key,
            case_id: Some(&id),
            child: true,
        };
        self.parts
            .work
            .enqueue(
                &scan.project,
                &scan.profile,
                scan.version,
                job,
                &scan.cancel,
            )
            .await?;
        Ok(())
    }

    /// Which followed projects need a compatible model: `{gap, projects}`.
    pub async fn model_status(&self) -> Result<Value> {
        let query = "SELECT e.id FROM entities e LEFT JOIN assistant_profiles p ON p.project_id=e.id
      WHERE e.kind='project' AND coalesce(e.data->>'memory_state','')<>'archived' AND e.id NOT IN (SELECT project_id FROM archived_projects) AND coalesce(p.config->>'active',1)";
        let followed = self
            .store
            .read(move |sql| Ok(sql::texts(&sql.query(query, &[])?, "id")))
            .await?;
        let state = self.state();
        let gaps: Vec<Gap> = followed
            .iter()
            .filter_map(|id| state.gaps.get(id).copied().flatten())
            .collect();
        let gap = if gaps.contains(&Gap::Disabled) {
            json!("disabled")
        } else if gaps.contains(&Gap::Local) {
            json!("local")
        } else {
            Value::Null
        };
        Ok(json!({ "gap": gap, "projects": gaps.len() }))
    }
}
