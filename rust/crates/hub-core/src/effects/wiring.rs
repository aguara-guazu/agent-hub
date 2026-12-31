//! The effects of the schedules with what they need. The decision store is opened on first use and
//! a failure to open it leaves each call failing until a later one succeeds.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::zone::{civil, system_zone};
use hub_js::{JsValue, iso_string, parse_date};
use hub_memory::Reply;
use hub_memory::assistants::notifications::brief_email_reminders;
use hub_memory::connectors::gmail_send::GmailSelfSender;
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::Web;
use hub_memory::data::{js, object, string};
use hub_memory::decisions::contract::{DecisionError, DecisionItemInput, DecisionRequestInput};
use hub_memory::decisions::exclusions::MemoryExclusionSink;
use hub_memory::decisions::replies::poll_gmail_replies;
use hub_memory::decisions::routes::{DecisionEffects, DecisionFailure, DeliveryChange, Redelivery};
use hub_memory::decisions::service::{DecisionService, Gated};
use hub_memory::decisions::store::{DecisionStore, DecisionStoreOptions};
use hub_memory::error::Error;
use hub_memory::schedules::artifacts::Artifacts as RunArtifacts;
use hub_memory::schedules::contract::{
    AttentionLine, Availabilities, DecisionRequest, DeliveryReceipt, Effects, Refusal,
};
use hub_memory::schedules::push_policy::{DelegatedPushPolicy, delegated_push_policy};
use hub_memory::schedules::store::Ledger;
use hub_memory::sql;
use hub_memory::store::Store;
use hub_store::{Param, Secret};

use crate::jira_server;
use crate::store::AUTOMATIONS;
use crate::upstream::Upstream;

use super::delivery::{Artifact, Artifacts, Deliveries, MailSources, Reminders};
use super::executor::{Adapter, Executor, REJECTED, SUCCEEDED};
use super::git_push::{InstalledGit, Pusher};
use super::git_push_adapter::{GitPushAdapter, Policies};
use super::jira::{self, ServerOf};
use super::review::{Approved, Review, ReviewError};
use super::slack::{SlackSelf, poll_replies};
use super::tools::{Catalog, EffectServers};

const KEY_NAME: &str = "decision-verifier";
const STORE_FILE: &str = "decisions.sqlite";
/// How far back the carryover looks.
const CARRYOVER_WINDOW_MS: i64 = 4 * 24 * 3_600_000;
const CARRYOVER_LIMIT: usize = 20;

pub type Automations = Arc<dyn Fn() -> bool + Send + Sync>;

/// What the effects are made of.
pub struct Parts {
    pub store: Store,
    pub owner_id: String,
    pub servers: Arc<dyn EffectServers>,
    pub google: Arc<GoogleAuth>,
    pub web: Arc<dyn Web>,
    /// Turned off, nothing is read, delivered to the executor or dispatched.
    pub automations: Automations,
    pub adapters: Vec<Arc<dyn Adapter>>,
}

struct Ready {
    decisions: Arc<DecisionStore>,
    service: Arc<DecisionService>,
    deliveries: Deliveries,
    executor: Executor,
    review: Arc<Review>,
}

pub struct CoreEffects {
    parts: Parts,
    ready: Mutex<Option<Arc<Ready>>>,
    dispatching: AtomicBool,
    approved: Approved,
}

fn lost(error: DecisionError) -> Error {
    match error {
        DecisionError::Memory(error) => error,
        DecisionError::Store(error) => error.into(),
        DecisionError::Rule { message, .. } => ContractError::new(409, message).into(),
    }
}

/// The key of the approval codes, kept in the vault and never beside the decisions.
fn verifier_key(store: &Store) -> Result<Vec<u8>, Error> {
    let vault = &store.context.vault;
    let saved = vault.read(KEY_NAME)?;
    let saved = saved.and_then(|saved| string(saved.expose().get("key")));
    if let Some(saved) = saved.filter(|saved| !saved.is_empty()) {
        return STANDARD
            .decode(saved)
            .map_err(|_| ContractError::internal().into());
    }
    let mut key = vec![0_u8; 32];
    getrandom::fill(&mut key).map_err(|_| ContractError::internal())?;
    let kept = object([("key", js(STANDARD.encode(&key)))]);
    vault.save(KEY_NAME, &Secret::new(kept))?;
    Ok(key)
}

/// The artifacts of the runs and the mail sources, read from the memory database.
struct Memory(Store);

impl Memory {
    async fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&hub_store::Transaction<'_>, i64) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let now = self.0.context.clock.now_ms();
        sql::write(&self.0.context.db, move |sql| work(sql, now)).await
    }

    fn enabled(&self, module: ModuleId) -> bool {
        self.0.context.switches.enabled(module)
    }

    /// The Google sources that are on: id, whether they read and send mail, and the account of the
    /// last sync.
    async fn google(&self) -> Result<Vec<(String, bool, bool, Option<String>)>, Error> {
        self.read(|sql, _| {
            let query = "SELECT id,config,cursor FROM connectors WHERE provider='google' AND \
                         enabled=1 ORDER BY created_at";
            let rows = sql.query(query, &[])?;
            let mut sources = Vec::new();
            for row in &rows {
                let config = row.json("config")?;
                let flag = |name| config.and_then(|config| config.get(name));
                let reads = flag("gmail_enabled") != Some(&JsValue::Bool(false));
                let sends = flag("gmail_send_enabled") == Some(&JsValue::Bool(true)) && reads;
                let mailbox = row.json("cursor")?.and_then(|cursor| cursor.get("gmail"));
                let mailbox = string(mailbox.and_then(|gmail| gmail.get("mailbox")));
                let mailbox = mailbox.filter(|mailbox| !mailbox.is_empty());
                sources.push((hub_memory::sql::text(row, "id"), reads, sends, mailbox));
            }
            Ok(sources)
        })
        .await
    }
}

impl Artifacts for Memory {
    fn load<'a>(
        &'a self,
        run_id: &'a str,
        artifact_id: &'a str,
    ) -> Reply<'a, Option<Artifact>, DecisionError> {
        Box::pin(async move {
            let (run, wanted) = (run_id.to_owned(), artifact_id.to_owned());
            let found = self
                .read(move |sql, now| {
                    let row = Ledger::new(sql, now).artifact_of_run(&run)?;
                    let row = row.filter(|row| hub_memory::sql::text(row, "id") == wanted);
                    Ok(row.map(|row| {
                        let text = |name| hub_memory::sql::text(&row, name);
                        let request = text("decision_request_ref");
                        Artifact {
                            kind: text("kind"),
                            title: text("title"),
                            body_md: text("body_md"),
                            decision_request_ref: Some(request).filter(|one| !one.is_empty()),
                        }
                    }))
                })
                .await?;
            Ok(found)
        })
    }
}

impl MailSources for Memory {
    fn sender(&self) -> Reply<'_, Option<String>, DecisionError> {
        Box::pin(async move {
            let sources = self.google().await?.into_iter();
            let mut sending = sources.filter(|(_, _, sends, _)| *sends);
            Ok(sending.next().map(|(id, ..)| id))
        })
    }

    fn awaiting_send(&self) -> Reply<'_, Option<Option<String>>, DecisionError> {
        Box::pin(async move {
            let sources = self.google().await?;
            if sources.iter().any(|(_, _, sends, _)| *sends) {
                return Ok(None);
            }
            let reading = sources.into_iter().find(|(_, reads, ..)| *reads);
            Ok(reading.map(|(.., mailbox)| mailbox))
        })
    }
}

impl Reminders for Memory {
    fn brief(&self) -> Reply<'_, String, DecisionError> {
        Box::pin(async move {
            if !self.enabled(ModuleId::Assistants) || !self.enabled(ModuleId::Memory) {
                return Ok(String::new());
            }
            let connections = self.enabled(ModuleId::Connections);
            let mcp = self.enabled(ModuleId::Mcp);
            let section = self
                .read(move |sql, now| brief_email_reminders(sql, now, connections, mcp))
                .await?;
            Ok(section)
        })
    }
}

fn counts(entries: &[(&str, usize)]) -> Vec<(hub_js::JsString, JsValue)> {
    let entries = entries.iter();
    entries
        .map(|(name, count)| ((*name).into(), JsValue::Number(*count as f64)))
        .collect()
}

fn skipped(reason: &str) -> JsValue {
    object([("skipped", js(reason))])
}

fn poll_counts(
    inspected: u32,
    consumed: u32,
    rejected: &std::collections::BTreeMap<&'static str, u32>,
) -> JsValue {
    let rejected = rejected
        .iter()
        .map(|(reason, count)| ((*reason).into(), JsValue::Number(f64::from(*count))));
    object([
        ("inspected", js(i64::from(inspected))),
        ("consumed", js(i64::from(consumed))),
        ("rejected", JsValue::Object(rejected.collect())),
    ])
}

fn failed_poll() -> JsValue {
    object([("error", js("Error"))])
}

/// `dd/mm, hh:mm` of this computer, as `es` writes it.
fn when(at: &str) -> String {
    let civil = parse_date(at).and_then(|at| civil(system_zone(), at));
    civil.map_or_else(
        || "Invalid Date".to_owned(),
        |at| format!("{}/{}, {:02}:{:02}", at.day, at.month, at.hour, at.minute),
    )
}

fn kind_name(kind: &str) -> Option<&'static str> {
    [
        "jira_worklog",
        "jira_transition",
        "jira_comment",
        "git_push",
        "info",
    ]
    .into_iter()
    .find(|known| *known == kind)
}

impl Policies for Memory {
    fn policy<'a>(&'a self, repo_id: &'a str) -> Reply<'a, Option<DelegatedPushPolicy>, String> {
        Box::pin(async move {
            let repository = repo_id.to_owned();
            self.read(move |sql, _| delegated_push_policy(sql, &repository))
                .await
                .map_err(|error| error.to_string())
        })
    }
}

/// Lets the next cycle of the dispatcher start, also when this one is dropped halfway.
struct Dispatching<'a>(&'a AtomicBool);

impl Drop for Dispatching<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl CoreEffects {
    pub fn new(parts: Parts) -> Self {
        Self {
            parts,
            ready: Mutex::default(),
            dispatching: AtomicBool::new(false),
            approved: Arc::default(),
        }
    }

    /// Over the catalog of the person: the three writings in Jira and the push of git. The server
    /// of Jira and the limits of a push are read again for each intent.
    pub fn connected(
        store: Store,
        upstream: Arc<Upstream>,
        google: Arc<GoogleAuth>,
        web: Arc<dyn Web>,
    ) -> Self {
        let chosen = upstream.clone();
        let server: ServerOf = Arc::new(move |_| {
            let owner = chosen.owner();
            let found = chosen
                .switches()
                .work(|sql| jira_server::current(sql, owner));
            // With none, the writing fails closed although another server publishes the tools.
            Some(found.ok().flatten().unwrap_or_else(|| "none".to_owned()))
        });
        let push = GitPushAdapter::new(
            Arc::new(Memory(store.clone())),
            Pusher {
                git: Arc::new(InstalledGit),
            },
            false,
        );
        let mut adapters = jira::adapters(Some(server));
        adapters.push(Arc::new(push));
        let (settings, switches) = (upstream.switches().clone(), store.context.switches.clone());
        let automations: Automations = Arc::new(move || {
            settings.setting(AUTOMATIONS).as_deref() != Some("0")
                && switches.enabled(ModuleId::Memory)
        });
        Self::new(Parts {
            owner_id: upstream.owner().to_owned(),
            servers: Arc::new(Catalog(upstream)),
            store,
            google,
            web,
            automations,
            adapters,
        })
    }

    /// What to call after items are approved: the dispatcher of the clock. Only the first one
    /// given is kept.
    pub fn on_approved(&self, kick: impl Fn() + Send + Sync + 'static) {
        let _ = self.approved.set(Box::new(kick));
    }

    fn open(&self, directory: &Path) -> Result<Ready, Error> {
        let store = &self.parts.store;
        let context = &store.context;
        let exclusions = Arc::new(MemoryExclusionSink {
            db: context.db.clone(),
        });
        let artifacts = Arc::new(RunArtifacts {
            store: store.clone(),
        });
        let options = DecisionStoreOptions {
            key: Secret::new(verifier_key(store)?),
            exclusions: exclusions.clone(),
            clock: context.clock.clone(),
            public_state: Some(artifacts.clone()),
            validate_effect: None,
        };
        let decisions = DecisionStore::open(&directory.join(STORE_FILE), options);
        let decisions = Arc::new(decisions.map_err(lost)?);
        decisions.recover().map_err(lost)?;
        decisions.resync_mirror().map_err(lost)?;
        let service = Arc::new(DecisionService::new(decisions.clone(), artifacts));
        let memory = Arc::new(Memory(store.clone()));
        let deliveries = Deliveries {
            store: decisions.clone(),
            artifacts: memory.clone(),
            reminders: memory.clone(),
            exclusions: exclusions.clone(),
            slack: SlackSelf {
                store: decisions.clone(),
                servers: self.parts.servers.clone(),
                exclusions,
            },
            mail: Arc::new(GmailSelfSender::new(
                self.parts.google.clone(),
                self.parts.web.clone(),
            )),
            sources: memory,
        };
        let executor = Executor::new(
            service.clone(),
            self.parts.adapters.clone(),
            self.parts.automations.clone(),
            self.parts.servers.clone(),
        );
        let review = Arc::new(Review {
            service: service.clone(),
            store: store.clone(),
            approved: self.approved.clone(),
        });
        Ok(Ready {
            decisions,
            service,
            deliveries,
            executor,
            review,
        })
    }

    fn ready(&self) -> Result<Arc<Ready>, Error> {
        let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ready) = ready.as_ref() {
            return Ok(ready.clone());
        }
        let opened = Arc::new(self.open(&self.parts.store.context.directory)?);
        *ready = Some(opened.clone());
        Ok(opened)
    }

    pub fn review(&self) -> Result<Arc<Review>, Error> {
        Ok(self.ready()?.review.clone())
    }

    /// The executor, for the reconciliation the person asks for.
    pub async fn receipt(&self, intent_id: &str) -> Result<JsValue, Error> {
        let ready = self.ready()?;
        let receipt = ready.executor.reconcile(intent_id).await.map_err(lost)?;
        let outcome = receipt.outcome;
        let mut entries = vec![
            ("intent_id".into(), js(receipt.intent_id.as_str())),
            ("state".into(), js(outcome.state)),
        ];
        if let Some(reference) = outcome.remote_ref {
            entries.push(("remote_ref".into(), js(reference)));
        }
        if let Some(code) = outcome.error_code {
            entries.push(("error_code".into(), js(code)));
        }
        Ok(JsValue::Object(entries))
    }

    /// Dispatches the approved intents one by one. An uncertain one never comes back by itself.
    async fn dispatch(&self) -> Result<JsValue, Error> {
        let automations = &self.parts.automations;
        if !automations() {
            return Ok(skipped("automations_off"));
        }
        if self.dispatching.swap(true, Ordering::SeqCst) {
            return Ok(skipped("in_flight"));
        }
        let _cycle = Dispatching(&self.dispatching);
        let ready = self.ready()?;
        let (mut attempted, mut succeeded, mut rejected, mut uncertain, mut errors) =
            (0, 0, 0, 0, 0);
        for intent in ready.service.dispatchable().await.map_err(lost)? {
            if !automations() {
                break;
            }
            let executed = ready
                .executor
                .execute_approved(&intent.intent_id, intent.generation)
                .await;
            attempted += 1;
            match executed.map(|receipt| receipt.outcome.state) {
                Err(_) => errors += 1,
                Ok(SUCCEEDED) => succeeded += 1,
                Ok(REJECTED) => rejected += 1,
                Ok(_) => uncertain += 1,
            }
        }
        let mut told = counts(&[
            ("attempted", attempted),
            ("succeeded", succeeded),
            ("rejected", rejected),
            ("uncertain", uncertain),
        ]);
        if errors > 0 {
            told.extend(counts(&[("errors", errors)]));
        }
        Ok(JsValue::Object(told))
    }

    /// Expires requests, reads the replies of Gmail and Slack and publishes the public state. A
    /// channel that fails does not stop the other.
    async fn replies(&self) -> Result<JsValue, Error> {
        if !(self.parts.automations)() {
            return Ok(skipped("automations_off"));
        }
        let ready = self.ready()?;
        let expired = ready.decisions.expire_due().map_err(lost)?;
        let switches = &self.parts.store.context.switches;
        let connections = switches.enabled(ModuleId::Connections);
        let mut consumed = 0;
        let connector = match connections {
            true => ready.deliveries.sources.sender().await,
            false => Ok(None),
        };
        let gmail = match connector {
            Ok(Some(connector)) => {
                let polled = poll_gmail_replies(
                    &ready.service,
                    &self.parts.google,
                    self.parts.web.as_ref(),
                    &connector,
                );
                match polled.await {
                    Ok(poll) => {
                        consumed += poll.consumed;
                        poll_counts(poll.inspected, poll.consumed, &poll.rejected)
                    }
                    Err(_) => failed_poll(),
                }
            }
            Ok(None) => JsValue::Null,
            Err(_) => failed_poll(),
        };
        let mut told = vec![
            ("expired".into(), JsValue::Number(expired as f64)),
            ("gmail".into(), gmail),
        ];
        if connections && switches.enabled(ModuleId::Mcp) {
            let servers = self.parts.servers.as_ref();
            let slack = match poll_replies(&ready.decisions, &ready.service, servers).await {
                Ok(poll) => {
                    consumed += poll.consumed;
                    poll_counts(poll.inspected, poll.consumed, &poll.rejected)
                }
                Err(_) => failed_poll(),
            };
            told.push(("slack".into(), slack));
        }
        if consumed > 0 {
            let actions = self.dispatch().await.unwrap_or_else(|_| {
                JsValue::Object(counts(&[
                    ("attempted", 0),
                    ("succeeded", 0),
                    ("rejected", 0),
                    ("uncertain", 0),
                    ("errors", 1),
                ]))
            });
            told.push(("actions".into(), actions));
        }
        // What could not be published stays marked for the next cycle.
        let _ = ready.decisions.flush_mirror().await;
        Ok(JsValue::Object(told))
    }
}

impl Effects for CoreEffects {
    fn available(&self) -> Reply<'_, Availabilities, Error> {
        Box::pin(async move { self.ready()?.deliveries.available().await.map_err(lost) })
    }

    fn deliver<'a>(
        &'a self,
        _delivery_id: &'a str,
        run_id: &'a str,
        artifact_id: &'a str,
        target: &'a str,
        _generation: f64,
    ) -> Reply<'a, DeliveryReceipt, Error> {
        Box::pin(async move {
            let ready = self.ready()?;
            let sent = ready.deliveries.deliver(run_id, artifact_id, target).await;
            let sent = sent.map_err(lost)?;
            Ok(DeliveryReceipt {
                state: sent.state.to_owned(),
                outbox_ref: sent.outbox_ref,
                error_code: sent.error_code.map(str::to_owned),
            })
        })
    }

    /// The items keep the number of the artifact: the person answers by it, and the `info` ones
    /// are not there.
    fn prepare_decision(&self, request: DecisionRequest) -> Reply<'_, String, Refusal> {
        Box::pin(async move {
            let number = |item: &JsValue| match item.get("ordinal") {
                Some(JsValue::Number(ordinal)) => *ordinal,
                _ => f64::NAN,
            };
            let mut items = request.items;
            items.sort_by(|left, right| number(left).total_cmp(&number(right)));
            let field = |item: &JsValue, name: &str| string(item.get(name)).unwrap_or_default();
            let actionable: Vec<_> = items
                .iter()
                .filter(|item| field(item, "kind") != "info")
                .map(|item| DecisionItemInput {
                    ordinal: Some(number(item)),
                    kind: field(item, "kind"),
                    project_id: field(item, "project_id"),
                    summary: field(item, "summary"),
                    exact_effect: item.get("effect").cloned().unwrap_or(JsValue::Null),
                    operation_key: string(item.get("operation_key")).filter(|key| !key.is_empty()),
                })
                .collect();
            if actionable.is_empty() {
                return Err(Refusal::DeliveryUnavailable);
            }
            let ready = self.ready().map_err(Refusal::Other)?;
            let input = DecisionRequestInput {
                run_id: request.run_id,
                artifact_id: request.artifact_id,
                owner_id: self.parts.owner_id.clone(),
                project_ids: request.project_ids,
                items: actionable,
                expires_at: request.expires_at,
            };
            let prepared = ready.service.prepare_decision(&input).await;
            match prepared.map_err(|error| Refusal::Other(lost(error)))? {
                Gated::Value(prepared) => Ok(prepared.request_id),
                Gated::Denied => Err(Refusal::HubRestart),
            }
        })
    }

    fn revoke_all(&self) -> Reply<'_, usize, Error> {
        Box::pin(async move { self.ready()?.decisions.revoke_all().map_err(lost) })
    }

    fn reply_tick(&self) -> Reply<'_, Option<JsValue>, Error> {
        Box::pin(async move { self.replies().await.map(Some) })
    }

    fn action_tick(&self) -> Reply<'_, Option<JsValue>, Error> {
        Box::pin(async move { self.dispatch().await.map(Some) })
    }

    /// Open requests with items to decide that can still be answered. No line holds the code.
    fn pending_responses(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        Box::pin(async move {
            let ready = self.ready()?;
            let mut lines = Vec::new();
            for request in ready.decisions.awaiting_reply().map_err(lost)? {
                if !ready
                    .service
                    .live(&request.request_id)
                    .await
                    .map_err(lost)?
                {
                    continue;
                }
                let items = if request.pending == 1 {
                    "ítem"
                } else {
                    "ítems"
                };
                let project = match &request.project_ids {
                    JsValue::Array(projects) if projects.len() == 1 => string(projects.first()),
                    _ => None,
                };
                lines.push(AttentionLine {
                    reference: request.run_id,
                    summary: format!(
                        "Decisión pendiente: {} {items} por aprobar (vence {})",
                        request.pending,
                        when(&request.expires_at)
                    ),
                    at: request.created_at,
                    project_id: project,
                    effect: None,
                    kind: None,
                });
            }
            Ok(lines)
        })
    }

    /// What a close proposed and never went out. Only requests of a close, so that what was carried
    /// once to a brief is not carried again.
    fn carryover_items(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        Box::pin(async move {
            let ready = self.ready()?;
            let since = self.parts.store.context.clock.now_ms() - CARRYOVER_WINDOW_MS;
            let since = iso_string(since).unwrap_or_default();
            let candidates = ready.decisions.carryover_items(&since, CARRYOVER_LIMIT);
            let candidates = candidates.map_err(lost)?;
            if candidates.is_empty() {
                return Ok(Vec::new());
            }
            let runs: Vec<_> = candidates.iter().map(|item| item.run_id.clone()).collect();
            let closes = Memory(self.parts.store.clone())
                .read(move |sql, _| {
                    let query =
                        "SELECT run_id FROM schedule_artifacts WHERE kind='close' AND run_id=$1";
                    let mut closes = Vec::new();
                    for run in runs {
                        let found = hub_memory::sql::one(sql, query, &[run.as_str().into()])?;
                        closes.extend(found.map(|_| run));
                    }
                    Ok(closes)
                })
                .await?;
            let carried = candidates
                .into_iter()
                .filter(|item| closes.contains(&item.run_id));
            Ok(carried
                .map(|item| AttentionLine {
                    kind: kind_name(&item.kind),
                    reference: item.run_id,
                    summary: item.summary,
                    at: item.expires_at,
                    project_id: Some(item.project_id),
                    effect: Some(item.effect),
                })
                .collect())
        })
    }
}

fn failure(error: ReviewError) -> DecisionFailure {
    match error {
        ReviewError::Refused(status, code) => DecisionFailure::Refused(status, code),
        ReviewError::Failed(error) => DecisionFailure::Failed(lost(error)),
    }
}

impl DecisionEffects for CoreEffects {
    fn view<'a>(&'a self, run_id: &'a str) -> Reply<'a, Option<JsValue>, DecisionFailure> {
        Box::pin(async move { self.review()?.view(run_id).await.map_err(failure) })
    }

    fn decide<'a>(
        &'a self,
        run_id: &'a str,
        approve: bool,
        ordinals: Vec<i64>,
        digest: Option<String>,
    ) -> Reply<'a, JsValue, DecisionFailure> {
        Box::pin(async move {
            let review = self.review()?;
            let done = review.decide(run_id, approve, ordinals, digest).await;
            done.map_err(failure)
        })
    }

    fn revise<'a>(
        &'a self,
        run_id: &'a str,
        ordinal: i64,
        seconds: f64,
    ) -> Reply<'a, JsValue, DecisionFailure> {
        Box::pin(async move {
            let review = self.review()?;
            review
                .revise(run_id, ordinal, seconds)
                .await
                .map_err(failure)
        })
    }

    fn repropose<'a>(&'a self, run_id: &'a str) -> Reply<'a, JsValue, DecisionFailure> {
        Box::pin(async move { self.review()?.repropose(run_id).await.map_err(failure) })
    }

    fn release_delivery<'a>(
        &'a self,
        run_id: &'a str,
        integration: &'a str,
    ) -> Reply<'a, usize, DecisionFailure> {
        Box::pin(async move {
            let review = self.review()?;
            review
                .release_delivery(run_id, integration)
                .map_err(failure)
        })
    }

    fn available(&self) -> Reply<'_, Availabilities, Error> {
        Effects::available(self)
    }

    fn execute_delivery(&self, delivery: Redelivery) -> Reply<'_, DeliveryReceipt, Error> {
        Box::pin(async move {
            self.deliver(
                &delivery.delivery_id,
                &delivery.run_id,
                &delivery.artifact_id,
                &delivery.target,
                delivery.generation,
            )
            .await
        })
    }

    fn reconcile<'a>(&'a self, intent_id: &'a str) -> Reply<'a, JsValue, Error> {
        Box::pin(self.receipt(intent_id))
    }

    fn set_delivery<'a>(&'a self, id: &'a str, change: DeliveryChange) -> Reply<'a, (), Error> {
        let patch: Vec<(&'static str, Param)> = match change {
            DeliveryChange::Sending { attempts } => {
                vec![
                    ("state", "sending".into()),
                    ("attempts", (attempts as f64).into()),
                ]
            }
            DeliveryChange::Cut => vec![
                ("state", "uncertain".into()),
                ("error_code", "retry_failed".into()),
            ],
            DeliveryChange::Done(receipt) => vec![
                ("state", receipt.state.into()),
                ("outbox_ref", receipt.outbox_ref.into()),
                ("error_code", receipt.error_code.into()),
            ],
        };
        let id = id.to_owned();
        Box::pin(async move {
            let context = &self.parts.store.context;
            let now = context.clock.now_ms();
            sql::write(&context.db, move |sql| {
                Ledger::new(sql, now).set_delivery(&id, &patch)
            })
            .await
        })
    }
}
