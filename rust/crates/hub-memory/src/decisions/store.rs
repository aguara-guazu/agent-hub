//! Private store of decisions: requests, items, channel bindings, outbox, consumed replies and
//! intents.
//!
//! It is its own SQLite file, outside full text search and embeddings, and no other module reads
//! its tables. Every change of state is a compare and set on the expected state inside
//! `BEGIN IMMEDIATE`; effects on outside systems never happen inside a transaction of this file.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use hub_js::JsValue;
use hub_store::Secret;
use hub_store::gate::{GateOptions, GatedDatabase};
use hub_store::locks::{
    Admission, DataHandleProvider, Registration, admission_for_lock, register_data_handle_provider,
};
use hub_store::paths::database_lock_path;
use rusqlite::{Connection, OptionalExtension, Params, Row, params};

use crate::context::Clock;
use crate::data::{new_id, object};
use crate::decisions::codes::{code_hmac, derive_code, format_code, same_hmac};
use crate::decisions::contract::{
    Approved, ConsumeResult, DecisionError, DecisionItemInput, DecisionRequestInput, Exclusion,
    ExclusionSink, FollowUpText, ParsedReply, PublicDecisionItem, PublicDecisionRequest,
    PublicState, PublicStateSink, Result, Selection, canonical_json, sha256,
};
use crate::decisions::verifier::MAX_FOLLOW_UP_CHARS;

pub const MAX_FAILED_ATTEMPTS: i64 = 5;
/// Highest item number the grammar of the replies can select.
const MAX_ORDINAL: f64 = 99.0;
pub const ACCOUNT_FAILURE_LIMIT: i64 = 10;
pub const ACCOUNT_FAILURE_WINDOW_MS: i64 = 10 * 60_000;
const SCHEMA_VERSION: i64 = 2;
const SCHEMA: &str = include_str!("schema.sql");
const LIVE_INTENT: &str = "('pending','prepared','dispatching','uncertain','succeeded')";

/// Checks the canonical effect of an item before it is stored or corrected.
pub type EffectValidator = dyn Fn(&str, &JsValue) -> Result<()> + Send + Sync;

pub struct DecisionStoreOptions {
    /// Secret of the verifier. It derives the codes and signs their HMAC, and is never stored here.
    pub key: Secret<Vec<u8>>,
    /// Required: no delivery is reserved or activated without it.
    pub exclusions: Arc<dyn ExclusionSink>,
    pub clock: Arc<dyn Clock>,
    pub public_state: Option<Arc<dyn PublicStateSink>>,
    pub validate_effect: Option<Box<EffectValidator>>,
}

#[derive(Clone, Debug)]
struct RequestRow {
    request_id: String,
    owner_id: String,
    run_id: String,
    artifact_id: String,
    revision: i64,
    canonical_digest: String,
    project_ids: String,
    expires_at: String,
    state: String,
    code_salt: i64,
    code_hmac: String,
    failed_attempts: i64,
}

impl RequestRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            request_id: row.get("request_id")?,
            owner_id: row.get("owner_id")?,
            run_id: row.get("run_id")?,
            artifact_id: row.get("artifact_id")?,
            revision: row.get("revision")?,
            canonical_digest: row.get("canonical_digest")?,
            project_ids: row.get("project_ids")?,
            expires_at: row.get("expires_at")?,
            state: row.get("state")?,
            code_salt: row.get("code_salt")?,
            code_hmac: row.get("code_hmac")?,
            failed_attempts: row.get("failed_attempts")?,
        })
    }
}

#[derive(Clone, Debug)]
struct ItemRow {
    request_id: String,
    item_id: String,
    ordinal: i64,
    kind: String,
    project_id: String,
    summary: String,
    exact_effect: String,
    effect_digest: String,
    operation_key: String,
    state: String,
}

impl ItemRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            request_id: row.get("request_id")?,
            item_id: row.get("item_id")?,
            ordinal: row.get("ordinal")?,
            kind: row.get("kind")?,
            project_id: row.get("project_id")?,
            summary: row.get("summary")?,
            exact_effect: row.get("exact_effect")?,
            effect_digest: row.get("effect_digest")?,
            operation_key: row.get("operation_key")?,
            state: row.get("state")?,
        })
    }
}

#[derive(Clone, Debug)]
struct OutboxRow {
    delivery_id: String,
    request_id: String,
    binding_id: String,
    integration: String,
    account: String,
    correlation: String,
    native_id: Option<String>,
    state: String,
}

impl OutboxRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            delivery_id: row.get("delivery_id")?,
            request_id: row.get("request_id")?,
            binding_id: row.get("binding_id")?,
            integration: row.get("integration")?,
            account: row.get("account")?,
            correlation: row.get("correlation")?,
            native_id: row.get("native_id")?,
            state: row.get("state")?,
        })
    }
}

#[derive(Clone, Debug)]
pub struct IntentRow {
    pub intent_id: String,
    pub request_id: String,
    pub item_id: String,
    pub kind: String,
    pub effect: String,
    pub effect_digest: String,
    pub operation_key: String,
    pub generation: i64,
    pub state: String,
    pub remote_ref: Option<String>,
    pub result_digest: Option<String>,
    pub error_code: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl IntentRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            intent_id: row.get("intent_id")?,
            request_id: row.get("request_id")?,
            item_id: row.get("item_id")?,
            kind: row.get("kind")?,
            effect: row.get("effect")?,
            effect_digest: row.get("effect_digest")?,
            operation_key: row.get("operation_key")?,
            generation: row.get("generation")?,
            state: row.get("state")?,
            remote_ref: row.get("remote_ref")?,
            result_digest: row.get("result_digest")?,
            error_code: row.get("error_code")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        })
    }
}

/// `correlation` is the `Message-ID` the hub writes in Gmail, and its own delivery mark in Slack.
#[derive(Clone, Debug, Default)]
pub struct ReserveDeliveryInput {
    pub request_id: String,
    pub integration: String,
    pub account: String,
    pub correlation: String,
    pub conversation: Option<String>,
    pub team: Option<String>,
    pub remote_user: Option<String>,
    pub provenance: String,
}

#[derive(Clone, Debug)]
pub struct Reservation {
    pub delivery_id: String,
    pub binding_id: String,
    pub correlation: String,
    /// `reserved` or `sending`.
    pub state: String,
}

/// `conversation` is where the message stayed (in Slack, the id of the direct message): it is left
/// out of ingestion and becomes the conversation of the binding.
#[derive(Clone, Debug, Default)]
pub struct NativeReceipt {
    pub native_id: String,
    pub thread_id: Option<String>,
    pub delivery_ref: Option<String>,
    pub conversation: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Binding {
    pub id: String,
    pub integration: String,
    pub account: String,
    pub conversation: Option<String>,
    pub team: Option<String>,
    pub remote_user: Option<String>,
    pub delivery_ref: Option<String>,
    pub state: String,
    pub delivery_state: String,
    pub correlations: Vec<String>,
    pub native_ids: Vec<String>,
    pub released_by_owner: bool,
}

#[derive(Clone, Debug)]
pub struct OpenBinding {
    pub binding_id: String,
    pub request_id: String,
    pub account: String,
}

#[derive(Clone, Debug)]
pub struct ApprovedItem {
    pub item_id: String,
    pub ordinal: i64,
    pub kind: String,
    pub project_id: String,
    pub effect_digest: String,
    pub state: String,
}

/// `reference` identifies the follow up (request, ordinal and message of origin); `consumed` turns
/// true once a consumer claimed it.
#[derive(Clone, Debug)]
pub struct FollowUp {
    pub reference: String,
    pub project_id: String,
    pub ordinal: i64,
    pub text: String,
    pub source: String,
    pub expires_at: String,
    pub consumed: bool,
}

#[derive(Clone, Debug)]
pub struct Awaiting {
    pub request_id: String,
    pub run_id: String,
    pub project_ids: JsValue,
    pub created_at: String,
    pub expires_at: String,
    pub pending: i64,
}

#[derive(Clone, Debug)]
pub struct Carryover {
    pub request_id: String,
    pub run_id: String,
    pub ordinal: i64,
    pub kind: String,
    pub project_id: String,
    pub summary: String,
    pub effect: JsValue,
    pub operation_key: String,
    pub expires_at: String,
}

#[derive(Clone, Debug)]
pub struct Prepared {
    pub request_id: String,
    pub revision: i64,
    pub created: bool,
}

#[derive(Clone, Debug)]
pub enum Claim {
    Claimed {
        intent: Box<IntentRow>,
        generation: i64,
    },
    Rejected(String),
}

#[derive(Clone, Debug)]
pub struct ReplyInput {
    pub integration: String,
    pub account: String,
    pub native_message_id: String,
    pub binding_id: String,
    pub parsed: ParsedReply,
}

#[derive(Clone, Debug)]
pub struct OwnerInput {
    pub request_id: String,
    pub approve: bool,
    pub ordinals: Vec<i64>,
    pub digest: Option<String>,
}

/// `state` is `succeeded`, `rejected_before_dispatch` or `uncertain`.
#[derive(Clone, Debug)]
pub struct Completion {
    pub state: String,
    pub remote_ref: Option<String>,
    pub result_digest: Option<String>,
    pub error_code: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct Recovered {
    pub uncertain: usize,
    pub reopened: usize,
    pub deliveries: usize,
}

/// An item about to be stored.
struct NewItem {
    item_id: String,
    ordinal: i64,
    kind: String,
    project_id: String,
    summary: String,
    exact: String,
    digest: String,
    operation_key: String,
}

impl NewItem {
    fn copy(item: &ItemRow) -> Self {
        Self {
            item_id: new_id(),
            ordinal: item.ordinal,
            kind: item.kind.clone(),
            project_id: item.project_id.clone(),
            summary: item.summary.clone(),
            exact: item.exact_effect.clone(),
            digest: item.effect_digest.clone(),
            operation_key: item.operation_key.clone(),
        }
    }
}

struct NewRequest<'a> {
    request_id: &'a str,
    owner_id: &'a str,
    run_id: &'a str,
    artifact_id: &'a str,
    revision: i64,
    project_ids: String,
    expires_at: &'a str,
    items: &'a [NewItem],
}

struct Origin<'a> {
    integration: &'a str,
    account: &'a str,
    native_message_id: &'a str,
}

/// An approval or a rejection, already authenticated.
struct Decision<'a> {
    approve: bool,
    wanted: &'a Selection,
    follow_ups: &'a [FollowUpText],
}

struct State {
    database: GatedDatabase,
    suspended: bool,
    restart_required: bool,
    closed: bool,
}

struct Inner {
    lock_path: PathBuf,
    state: Mutex<State>,
    registration: Mutex<Option<Registration>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn configure(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000; PRAGMA \
         synchronous=FULL;",
    )?;
    connection.execute_batch(SCHEMA)?;
    connection.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES (?, ?)",
        params!["schema_version", SCHEMA_VERSION.to_string()],
    )?;
    Ok(())
}

struct Provider(Weak<Inner>);

impl DataHandleProvider for Provider {
    fn suspend(&self) -> hub_store::Result<bool> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(false);
        };
        let mut state = locked(&inner.state);
        if state.suspended || state.closed {
            return Ok(false);
        }
        state.suspended = true;
        state.database.release()?;
        Ok(true)
    }

    fn resume(&self) -> hub_store::Result<()> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let mut state = locked(&inner.state);
        if !state.suspended || state.closed {
            return Ok(());
        }
        let opened = match state.database.reopen() {
            Ok(connection) => configure(connection),
            Err(error) => Err(error.into()),
        };
        match opened {
            Ok(()) => {
                state.suspended = false;
                Ok(())
            }
            Err(error) => {
                state.restart_required = true;
                Err(match error {
                    DecisionError::Store(error) => error,
                    other => hub_store::Error::rejected(other.to_string()),
                })
            }
        }
    }

    fn restart_required(&self) {
        if let Some(inner) = self.0.upgrade() {
            let mut state = locked(&inner.state);
            state.restart_required = true;
            state.suspended = true;
        }
    }
}

fn find<T>(
    sql: &Connection,
    query: &str,
    params: impl Params,
    read: fn(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>> {
    Ok(sql.query_row(query, params, read).optional()?)
}

fn every<T>(
    sql: &Connection,
    query: &str,
    params: impl Params,
    read: fn(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut statement = sql.prepare(query)?;
    let rows = statement.query_map(params, read)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn hit(sql: &Connection, query: &str, params: impl Params) -> Result<bool> {
    Ok(sql.prepare(query)?.exists(params)?)
}

fn first_text(row: &Row<'_>) -> rusqlite::Result<String> {
    row.get(0)
}

fn request(sql: &Connection, id: &str) -> Result<RequestRow> {
    find(
        sql,
        "SELECT * FROM decision_requests WHERE request_id = ?",
        [id],
        RequestRow::read,
    )?
    .ok_or_else(|| DecisionError::rule("request_not_found"))
}

fn items_of(sql: &Connection, request: &str) -> Result<Vec<ItemRow>> {
    every(
        sql,
        "SELECT * FROM decision_items WHERE request_id = ? ORDER BY ordinal",
        [request],
        ItemRow::read,
    )
}

fn pending_items(sql: &Connection, request: &str) -> Result<Vec<ItemRow>> {
    every(
        sql,
        "SELECT * FROM decision_items WHERE request_id = ? AND state = 'pending'",
        [request],
        ItemRow::read,
    )
}

fn intent(sql: &Connection, id: &str) -> Result<Option<IntentRow>> {
    find(
        sql,
        "SELECT * FROM action_intents WHERE intent_id = ?",
        [id],
        IntentRow::read,
    )
}

/// An intent with the same digest or operation that is alive, uncertain or done: it must never be
/// proposed again, because it may have happened.
fn operation_live(sql: &Connection, digest: &str, operation: &str) -> Result<bool> {
    hit(
        sql,
        &format!(
            "SELECT 1 FROM action_intents WHERE (effect_digest = ? OR operation_key = ?) AND \
             state IN {LIVE_INTENT}"
        ),
        [digest, operation],
    )
}

fn public_request(sql: &Connection, id: &str) -> Result<PublicDecisionRequest> {
    let row = request(sql, id)?;
    let items = items_of(sql, id)?
        .into_iter()
        .map(|item| PublicDecisionItem {
            ordinal: item.ordinal,
            kind: item.kind,
            summary: item.summary,
            state: item.state,
            effect_digest: item.effect_digest,
        });
    Ok(PublicDecisionRequest {
        items: items.collect(),
        request_id: row.request_id,
        run_id: row.run_id,
        revision: row.revision,
        state: row.state,
        expires_at: row.expires_at,
        canonical_digest: row.canonical_digest,
    })
}

fn request_digest(new: &NewRequest<'_>) -> String {
    let items = new.items.iter().map(|item| {
        object([
            ("ordinal", crate::data::js(item.ordinal)),
            ("kind", crate::data::js(item.kind.as_str())),
            ("project_id", crate::data::js(item.project_id.as_str())),
            ("effect_digest", crate::data::js(item.digest.as_str())),
            (
                "operation_key",
                crate::data::js(item.operation_key.as_str()),
            ),
        ])
    });
    sha256(&canonical_json(&object([
        ("v", crate::data::js(2)),
        ("owner", crate::data::js(new.owner_id)),
        ("run", crate::data::js(new.run_id)),
        ("artifact", crate::data::js(new.artifact_id)),
        ("revision", crate::data::js(new.revision)),
        ("expires_at", crate::data::js(new.expires_at)),
        ("items", JsValue::Array(items.collect())),
    ])))
}

fn project_list(projects: &[String]) -> String {
    let projects = projects.iter().map(|id| crate::data::js(id.as_str()));
    hub_js::stringify(&JsValue::Array(projects.collect()))
}

fn parsed_json(text: &str) -> Result<JsValue> {
    hub_js::parse(text).map_err(|error| hub_store::Error::rejected(error.to_string()).into())
}

pub struct DecisionStore {
    inner: Arc<Inner>,
    options: DecisionStoreOptions,
    /// Items whose public state has to be sent again, as `(request, item)` in order of change.
    dirty: Mutex<Vec<(String, String)>>,
}

impl DecisionStore {
    pub fn open(file: &Path, options: DecisionStoreOptions) -> Result<Self> {
        if options.key.expose().len() < 32 {
            return Err(DecisionError::Rule {
                code: "weak_key",
                message: "La clave del verificador debe tener al menos 32 bytes",
            });
        }
        let gate = GateOptions {
            busy_timeout: Duration::from_secs(5),
            ..GateOptions::default()
        };
        let database = GatedDatabase::open(file, gate)?;
        configure(database.connection()?)?;
        let lock_path = database_lock_path(&database.identity().path)?;
        let inner = Arc::new(Inner {
            lock_path: lock_path.clone(),
            state: Mutex::new(State {
                database,
                suspended: false,
                restart_required: false,
                closed: false,
            }),
            registration: Mutex::default(),
        });
        let provider = Arc::new(Provider(Arc::downgrade(&inner)));
        let registration = register_data_handle_provider(&lock_path, provider)?;
        *locked(&inner.registration) = Some(registration);
        Ok(Self {
            inner,
            options,
            dirty: Mutex::default(),
        })
    }

    pub fn close(&self) -> Result<()> {
        let mut state = locked(&self.inner.state);
        if !state.closed && !state.suspended {
            state.database.release()?;
        }
        state.closed = true;
        *locked(&self.inner.registration) = None;
        Ok(())
    }

    fn with<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let state = locked(&self.inner.state);
        if state.restart_required {
            return Err(hub_store::Error::unavailable("restart_required").into());
        }
        let admission = admission_for_lock(&self.inner.lock_path)?;
        if admission != Admission::Open {
            return Err(admission.error().into());
        }
        if state.suspended || state.closed {
            return Err(hub_store::Error::unavailable("database_suspended").into());
        }
        work(state.database.connection()?)
    }

    fn tx<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.with(|sql| {
            sql.execute_batch("BEGIN IMMEDIATE")?;
            let done = work(sql).and_then(|value| {
                sql.execute_batch("COMMIT")?;
                Ok(value)
            });
            if done.is_err() {
                // The connection may have aborted the transaction already.
                let _ = sql.execute_batch("ROLLBACK");
            }
            done
        })
    }

    fn now_ms(&self) -> i64 {
        self.options.clock.now_ms()
    }

    fn iso(&self) -> String {
        hub_js::iso_string(self.now_ms()).unwrap_or_default()
    }

    /// The clock of the store, so that other gates compare expiries against the same time.
    pub fn clock(&self) -> i64 {
        self.now_ms()
    }

    fn mark(&self, request: &str, item: &str) {
        let mut dirty = locked(&self.dirty);
        let key = (request.to_owned(), item.to_owned());
        if !dirty.contains(&key) {
            dirty.push(key);
        }
    }

    /// Creates the request of a run. Idempotent by run and revision 1. With other items, a request
    /// that never left the store is replaced; one delivered, answered or with intents is a
    /// conflict.
    pub fn prepare_decision(&self, input: &DecisionRequestInput) -> Result<Prepared> {
        let invalid = |message| DecisionError::Rule {
            code: "invalid_ordinals",
            message,
        };
        let explicit = input
            .items
            .iter()
            .filter(|item| item.ordinal.is_some())
            .count();
        if explicit != 0 && explicit != input.items.len() {
            return Err(invalid("Todos los ítems llevan número o ninguno"));
        }
        let numbers: Vec<f64> = input
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| item.ordinal.unwrap_or((index + 1) as f64))
            .collect();
        let unique: HashSet<u64> = numbers.iter().map(|number| number.to_bits()).collect();
        if numbers
            .iter()
            .any(|&number| number.fract() != 0.0 || !(1.0..=MAX_ORDINAL).contains(&number))
            || unique.len() != numbers.len()
        {
            return Err(invalid(
                "Los números de ítem deben ser enteros únicos mayores que 0",
            ));
        }
        let mut items = input
            .items
            .iter()
            .zip(numbers)
            .map(|(item, number)| self.build_item(item, number as i64))
            .collect::<Result<Vec<_>>>()?;
        items.sort_by_key(|item| item.ordinal);
        let request_id = new_id();
        let new = NewRequest {
            request_id: &request_id,
            owner_id: &input.owner_id,
            run_id: &input.run_id,
            artifact_id: &input.artifact_id,
            revision: 1,
            project_ids: project_list(&input.project_ids),
            expires_at: &input.expires_at,
            items: &items,
        };
        let digest = request_digest(&new);
        self.tx(|sql| {
            let existing = find(
                sql,
                "SELECT * FROM decision_requests WHERE run_id = ? AND revision = 1",
                [&input.run_id],
                RequestRow::read,
            )?;
            if let Some(existing) = existing {
                if existing.canonical_digest == digest {
                    return Ok(Prepared {
                        request_id: existing.request_id,
                        revision: 1,
                        created: false,
                    });
                }
                // The run was computed again after a failure before its artifact.
                let id = [&existing.request_id];
                let mut touched = false;
                for table in ["outbox", "channel_bindings", "action_intents", "inbound"] {
                    let query = format!("SELECT 1 FROM {table} WHERE request_id = ?");
                    touched = touched || hit(sql, &query, id)?;
                }
                if touched || existing.state != "open" {
                    return Err(DecisionError::Rule {
                        code: "request_conflict",
                        message: "La solicitud de este run ya existe con otro contenido",
                    });
                }
                sql.execute("DELETE FROM decision_items WHERE request_id = ?", id)?;
                sql.execute("DELETE FROM decision_requests WHERE request_id = ?", id)?;
            }
            self.insert_request(sql, &new)?;
            Ok(Prepared {
                request_id: request_id.clone(),
                revision: 1,
                created: true,
            })
        })
    }

    fn build_item(&self, item: &DecisionItemInput, ordinal: i64) -> Result<NewItem> {
        if let Some(validate) = &self.options.validate_effect {
            validate(&item.kind, &item.exact_effect)?;
        }
        let exact = canonical_json(&item.exact_effect);
        let digest = sha256(&exact);
        Ok(NewItem {
            item_id: new_id(),
            ordinal,
            kind: item.kind.clone(),
            project_id: item.project_id.clone(),
            summary: item.summary.clone(),
            operation_key: item.operation_key.clone().unwrap_or_else(|| digest.clone()),
            exact,
            digest,
        })
    }

    fn insert_request(&self, sql: &Connection, new: &NewRequest<'_>) -> Result<()> {
        let at = self.iso();
        let key = self.options.key.expose();
        let mut salt = 0;
        loop {
            let code = derive_code(key, new.owner_id, new.request_id, new.revision, salt);
            let hmac = code_hmac(key, new.owner_id, &code);
            let taken = hit(
                sql,
                "SELECT 1 FROM decision_requests WHERE owner_id = ? AND code_hmac = ? AND state \
                 IN ('open','locked')",
                [new.owner_id, &hmac],
            )?;
            if taken {
                salt += 1;
                continue;
            }
            sql.execute(
                "INSERT INTO decision_requests(request_id, owner_id, run_id, artifact_id, \
                 revision, canonical_digest, project_ids, expires_at, state, code_salt, \
                 code_hmac, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'open', ?, \
                 ?, ?, ?)",
                params![
                    new.request_id,
                    new.owner_id,
                    new.run_id,
                    new.artifact_id,
                    new.revision,
                    request_digest(new),
                    new.project_ids,
                    new.expires_at,
                    salt,
                    hmac,
                    at,
                    at
                ],
            )?;
            break;
        }
        for item in new.items {
            sql.execute(
                "INSERT INTO decision_items(request_id, item_id, ordinal, kind, project_id, \
                 summary, exact_effect, effect_digest, operation_key, state) VALUES (?, ?, ?, ?, \
                 ?, ?, ?, ?, ?, 'pending')",
                params![
                    new.request_id,
                    item.item_id,
                    item.ordinal,
                    item.kind,
                    item.project_id,
                    item.summary,
                    item.exact,
                    item.digest,
                    item.operation_key
                ],
            )?;
            self.mark(new.request_id, &item.item_id);
        }
        Ok(())
    }

    /// The code of a request, only for the transport and the authenticated route of the app.
    pub fn code_for(&self, request_id: &str) -> Result<String> {
        let row = self.with(|sql| request(sql, request_id))?;
        Ok(format_code(&derive_code(
            self.options.key.expose(),
            &row.owner_id,
            &row.request_id,
            row.revision,
            row.code_salt,
        )))
    }

    pub fn public_request(&self, request_id: &str) -> Result<PublicDecisionRequest> {
        self.with(|sql| public_request(sql, request_id))
    }

    /// Whether the request exists in this file, which a restored copy may not have. It proves
    /// existence, not current authority.
    pub fn authority_of(&self, request_id: &str) -> Result<&'static str> {
        let found = self.with(|sql| {
            hit(
                sql,
                "SELECT 1 FROM decision_requests WHERE request_id = ?",
                [request_id],
            )
        })?;
        Ok(if found {
            "verified"
        } else {
            "authority_unavailable"
        })
    }

    /// Approved items of a request with the state of their intent, without code or effect.
    pub fn approved_items(&self, request_id: &str) -> Result<Vec<ApprovedItem>> {
        self.with(|sql| {
            every(
                sql,
                "SELECT i.item_id, i.ordinal, i.kind, i.project_id, i.effect_digest, a.state FROM \
                 decision_items i JOIN action_intents a ON a.request_id = i.request_id AND \
                 a.item_id = i.item_id WHERE i.request_id = ? ORDER BY i.ordinal",
                [request_id],
                |row| {
                    Ok(ApprovedItem {
                        item_id: row.get(0)?,
                        ordinal: row.get(1)?,
                        kind: row.get(2)?,
                        project_id: row.get(3)?,
                        effect_digest: row.get(4)?,
                        state: row.get(5)?,
                    })
                },
            )
        })
    }

    /// What the person wrote in the reply that approved an item, one per project. Free text of the
    /// person: it is neither run as a command nor logged.
    pub fn follow_ups(&self, request_id: &str) -> Result<Vec<FollowUp>> {
        self.with(|sql| {
            let Some(expires_at) = find(
                sql,
                "SELECT expires_at FROM decision_requests WHERE request_id = ?",
                [request_id],
                first_text,
            )?
            else {
                return Ok(Vec::new());
            };
            let mut statement = sql.prepare(
                "SELECT f.project_id, f.ordinal, f.text, f.integration, f.native_message_id, \
                 EXISTS(SELECT 1 FROM follow_up_claims c WHERE c.request_id = f.request_id AND \
                 c.project_id = f.project_id) AS claimed FROM follow_ups f WHERE f.request_id = ? \
                 ORDER BY f.ordinal",
            )?;
            let rows = statement.query_map([request_id], |row| {
                let ordinal: i64 = row.get(1)?;
                let message: String = row.get(4)?;
                let mut reference = sha256(&format!("{request_id}\0{ordinal}\0{message}"));
                reference.truncate(32);
                Ok(FollowUp {
                    reference,
                    project_id: row.get(0)?,
                    ordinal,
                    text: row.get(2)?,
                    source: row.get(3)?,
                    expires_at: expires_at.clone(),
                    consumed: row.get::<_, i64>(5)? == 1,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Idempotent by request and project: the same consumer may repeat it, and another one never
    /// receives the follow up twice.
    pub fn claim_follow_up(
        &self,
        request_id: &str,
        project_id: &str,
        consumer: &str,
    ) -> Result<&'static str> {
        self.tx(|sql| {
            let key = [request_id, project_id];
            let query = "SELECT 1 FROM follow_ups WHERE request_id = ? AND project_id = ?";
            if !hit(sql, query, key)? {
                return Ok("not_found");
            }
            let prior = find(
                sql,
                "SELECT consumer_ref FROM follow_up_claims WHERE request_id = ? AND project_id = ?",
                key,
                first_text,
            )?;
            if let Some(prior) = prior {
                return Ok(if prior == consumer {
                    "already_claimed_by_same"
                } else {
                    "already_claimed_by_other"
                });
            }
            sql.execute(
                "INSERT INTO follow_up_claims(request_id, project_id, consumer_ref, claimed_at) \
                 VALUES (?, ?, ?, ?)",
                params![request_id, project_id, consumer, self.iso()],
            )?;
            Ok("claimed")
        })
    }

    /// Requests of a run, newest first.
    pub fn requests_of_run(&self, run_id: &str) -> Result<Vec<PublicDecisionRequest>> {
        self.with(|sql| {
            let ids = every(
                sql,
                "SELECT request_id FROM decision_requests WHERE run_id = ? ORDER BY revision DESC",
                [run_id],
                first_text,
            )?;
            ids.iter().map(|id| public_request(sql, id)).collect()
        })
    }

    /// A new revision that corrects one pending item. It is refused while intents are pending or
    /// prepared. The previous revision turns `superseded`; the new one copies the pending items,
    /// keeps their `operation_key` and has to be approved again.
    pub fn revise_request(
        &self,
        request_id: &str,
        ordinal: i64,
        effect: &JsValue,
        expires_at: Option<&str>,
    ) -> Result<(String, i64)> {
        self.tx(|sql| {
            let old = request(sql, request_id)?;
            if old.state != "open" {
                return Err(DecisionError::rule("request_not_open"));
            }
            let waiting = hit(
                sql,
                "SELECT 1 FROM action_intents WHERE request_id = ? AND state IN \
                 ('pending','prepared')",
                [request_id],
            )?;
            if waiting {
                return Err(DecisionError::rule("request_has_pending_dispatch"));
            }
            let items = items_of(sql, request_id)?;
            let refused = || DecisionError::rule("item_not_revisable");
            let target = items
                .iter()
                .find(|item| item.ordinal == ordinal)
                .filter(|item| item.state == "pending")
                .ok_or_else(refused)?;
            let dispatched = hit(
                sql,
                "SELECT 1 FROM action_intents WHERE request_id = ? AND item_id = ?",
                [request_id, &target.item_id],
            )?;
            if dispatched {
                return Err(refused());
            }
            let next = items
                .iter()
                .filter(|item| item.state == "pending")
                .map(|item| {
                    if item.ordinal != ordinal {
                        return Ok(NewItem::copy(item));
                    }
                    let corrected = DecisionItemInput {
                        ordinal: None,
                        kind: item.kind.clone(),
                        project_id: item.project_id.clone(),
                        summary: item.summary.clone(),
                        exact_effect: effect.clone(),
                        operation_key: Some(item.operation_key.clone()),
                    };
                    self.build_item(&corrected, item.ordinal)
                })
                .collect::<Result<Vec<_>>>()?;
            let (revision, id) = (old.revision + 1, new_id());
            sql.execute(
                "UPDATE decision_requests SET state = 'superseded', updated_at = ? WHERE \
                 request_id = ? AND state = 'open'",
                params![self.iso(), request_id],
            )?;
            for item in items.iter().filter(|item| item.state == "pending") {
                self.set_item_state(sql, item, "superseded")?;
            }
            self.insert_request(
                sql,
                &NewRequest {
                    request_id: &id,
                    owner_id: &old.owner_id,
                    run_id: &old.run_id,
                    artifact_id: &old.artifact_id,
                    revision,
                    project_ids: old.project_ids.clone(),
                    expires_at: expires_at.unwrap_or(&old.expires_at),
                    items: &next,
                },
            )?;
            Ok((id, revision))
        })
    }

    /// Revokes the request and every intent that did not dispatch yet.
    pub fn revoke_request(&self, request_id: &str) -> Result<()> {
        self.tx(|sql| {
            let row = request(sql, request_id)?;
            self.revoke(sql, &row)
        })
    }

    fn revoke(&self, sql: &Connection, row: &RequestRow) -> Result<()> {
        if matches!(row.state.as_str(), "expired" | "revoked" | "superseded") {
            return Ok(());
        }
        sql.execute(
            "UPDATE decision_requests SET state = 'revoked', updated_at = ? WHERE request_id = ?",
            params![self.iso(), row.request_id],
        )?;
        for item in pending_items(sql, &row.request_id)? {
            self.set_item_state(sql, &item, "revoked")?;
        }
        self.reject_intents(sql, "request_id = ?", &row.request_id, "revoked")
    }

    /// Revokes every request with something left to approve or to dispatch.
    pub fn revoke_all(&self) -> Result<usize> {
        self.tx(|sql| {
            let rows = every(
                sql,
                "SELECT r.* FROM decision_requests r WHERE r.state IN ('open','locked') OR \
                 (r.state = 'closed' AND EXISTS (SELECT 1 FROM action_intents a WHERE \
                 a.request_id = r.request_id AND a.state IN ('pending','prepared')))",
                [],
                RequestRow::read,
            )?;
            for row in &rows {
                self.revoke(sql, row)?;
            }
            Ok(rows.len())
        })
    }

    /// Expires requests and rejects approved intents that did not dispatch in time.
    pub fn expire_due(&self) -> Result<usize> {
        self.tx(|sql| {
            let at = self.iso();
            let rows = every(
                sql,
                "SELECT * FROM decision_requests WHERE state IN ('open','locked') AND expires_at \
                 <= ?",
                [&at],
                RequestRow::read,
            )?;
            for row in &rows {
                self.close_request(sql, row, "expired", "expired")?;
            }
            self.reject_intents(
                sql,
                "request_id IN (SELECT request_id FROM decision_requests WHERE expires_at <= ?)",
                &at,
                "expired",
            )?;
            Ok(rows.len())
        })
    }

    fn close_request(
        &self,
        sql: &Connection,
        row: &RequestRow,
        state: &str,
        item_state: &str,
    ) -> Result<()> {
        sql.execute(
            "UPDATE decision_requests SET state = ?, updated_at = ? WHERE request_id = ?",
            params![state, self.iso(), row.request_id],
        )?;
        for item in pending_items(sql, &row.request_id)? {
            self.set_item_state(sql, &item, item_state)?;
        }
        Ok(())
    }

    fn reject_intents(
        &self,
        sql: &Connection,
        condition: &str,
        value: &str,
        code: &str,
    ) -> Result<()> {
        let query = format!(
            "SELECT * FROM action_intents WHERE state IN ('pending','prepared') AND {condition}"
        );
        for row in every(sql, &query, [value], IntentRow::read)? {
            self.reject(sql, &row, code)?;
        }
        Ok(())
    }

    fn reject(&self, sql: &Connection, intent: &IntentRow, code: &str) -> Result<()> {
        sql.execute(
            "UPDATE action_intents SET state = 'rejected_before_dispatch', error_code = ?, \
             updated_at = ? WHERE intent_id = ? AND state IN ('pending','prepared')",
            params![code, self.iso(), intent.intent_id],
        )?;
        self.mark(&intent.request_id, &intent.item_id);
        Ok(())
    }

    fn set_item_state(&self, sql: &Connection, item: &ItemRow, state: &str) -> Result<()> {
        sql.execute(
            "UPDATE decision_items SET state = ? WHERE request_id = ? AND item_id = ?",
            params![state, item.request_id, item.item_id],
        )?;
        self.mark(&item.request_id, &item.item_id);
        Ok(())
    }

    /// Reserves the delivery by request, integration and account: the own correlation and the
    /// binding are stored, and the exclusion recorded, before anything is sent. A `sent` or
    /// `uncertain` delivery is not reserved again.
    pub async fn reserve_delivery(&self, input: &ReserveDeliveryInput) -> Result<Reservation> {
        let not_open = || DecisionError::rule("request_not_open");
        if self.with(|sql| request(sql, &input.request_id))?.state != "open" {
            return Err(not_open());
        }
        let entry = |kind, native_id: &str| Exclusion {
            integration: input.integration.clone(),
            account: input.account.clone(),
            kind,
            native_id: native_id.to_owned(),
        };
        let exclusion = if input.integration == "gmail" {
            Some(entry("rfc_message_id", &input.correlation))
        } else {
            let conversation = input.conversation.as_deref().filter(|id| !id.is_empty());
            conversation.map(|id| entry("conversation", id))
        };
        if let Some(exclusion) = exclusion {
            self.options.exclusions.add(vec![exclusion]).await?;
        }
        self.tx(|sql| {
            let row = request(sql, &input.request_id)?;
            if row.state != "open" {
                return Err(not_open());
            }
            let prior = find(
                sql,
                "SELECT * FROM outbox WHERE request_id = ? AND integration = ? AND account = ? \
                 AND state <> 'failed'",
                [&input.request_id, &input.integration, &input.account],
                OutboxRow::read,
            )?;
            if let Some(prior) = prior {
                if matches!(prior.state.as_str(), "reserved" | "sending") {
                    return Ok(Reservation {
                        delivery_id: prior.delivery_id,
                        binding_id: prior.binding_id,
                        correlation: prior.correlation,
                        state: prior.state,
                    });
                }
                return Err(DecisionError::rule("delivery_already_dispatched"));
            }
            let (delivery_id, binding_id, at) = (new_id(), new_id(), self.iso());
            sql.execute(
                "INSERT INTO channel_bindings(id, request_id, owner_id, integration, account, \
                 conversation, team, remote_user, provenance, state, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'reserved', ?, ?)",
                params![
                    binding_id,
                    input.request_id,
                    row.owner_id,
                    input.integration,
                    input.account,
                    input.conversation,
                    input.team,
                    input.remote_user,
                    input.provenance,
                    at,
                    at
                ],
            )?;
            sql.execute(
                "INSERT INTO outbox(delivery_id, request_id, binding_id, integration, account, \
                 correlation, state, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, \
                 'reserved', ?, ?)",
                params![
                    delivery_id,
                    input.request_id,
                    binding_id,
                    input.integration,
                    input.account,
                    input.correlation,
                    at,
                    at
                ],
            )?;
            Ok(Reservation {
                delivery_id,
                binding_id,
                correlation: input.correlation.clone(),
                state: "reserved".to_owned(),
            })
        })
    }

    fn outbox(sql: &Connection, delivery_id: &str) -> Result<OutboxRow> {
        find(
            sql,
            "SELECT * FROM outbox WHERE delivery_id = ?",
            [delivery_id],
            OutboxRow::read,
        )?
        .ok_or_else(|| DecisionError::rule("delivery_not_found"))
    }

    /// Stores `sending` before the network is used. `false` when another actor claimed the send,
    /// and whoever receives it must not send.
    pub fn begin_send(&self, delivery_id: &str) -> Result<bool> {
        self.tx(|sql| {
            let row = Self::outbox(sql, delivery_id)?;
            if request(sql, &row.request_id)?.state != "open" {
                return Ok(false);
            }
            let changed = sql.execute(
                "UPDATE outbox SET state = 'sending', updated_at = ? WHERE delivery_id = ? AND \
                 state = 'reserved'",
                params![self.iso(), delivery_id],
            )?;
            Ok(changed == 1)
        })
    }

    /// Records the native receipt after the send and activates the binding. Only from `sending`.
    pub async fn record_native(&self, delivery_id: &str, native: &NativeReceipt) -> Result<()> {
        self.finish_sent(delivery_id, native, "('sending')").await
    }

    async fn finish_sent(
        &self,
        delivery_id: &str,
        native: &NativeReceipt,
        from: &str,
    ) -> Result<()> {
        let row = self.with(|sql| Self::outbox(sql, delivery_id))?;
        let entry = |kind, native_id: &str| Exclusion {
            integration: row.integration.clone(),
            account: row.account.clone(),
            kind,
            native_id: native_id.to_owned(),
        };
        let given = |value: &Option<String>| value.clone().filter(|value| !value.is_empty());
        let mut entries = vec![entry("message", &native.native_id)];
        if let Some(thread) = given(&native.thread_id) {
            entries.push(entry("thread", &thread));
        }
        if let Some(conversation) = given(&native.conversation) {
            entries.push(entry("conversation", &conversation));
        }
        self.options.exclusions.add(entries).await?;
        self.tx(|sql| {
            let at = self.iso();
            let query = format!(
                "UPDATE outbox SET state = 'sent', native_id = ?, native_thread = ?, updated_at = \
                 ? WHERE delivery_id = ? AND state IN {from}"
            );
            let changed = sql.execute(
                &query,
                params![native.native_id, native.thread_id, at, delivery_id],
            )?;
            if changed != 1 {
                return Err(DecisionError::Rule {
                    code: "bad_transition",
                    message: "La entrega no está en un estado que admita este recibo",
                });
            }
            let conversation = native.conversation.as_ref().or(native.thread_id.as_ref());
            let reference = native.delivery_ref.as_ref().unwrap_or(&native.native_id);
            sql.execute(
                "UPDATE channel_bindings SET state = 'active', conversation = COALESCE(?, \
                 conversation), delivery_ref = ?, updated_at = ? WHERE id = ?",
                params![conversation, reference, at, row.binding_id],
            )?;
            Ok(())
        })
    }

    fn close_delivery(
        &self,
        delivery_id: &str,
        state: &str,
        from: &str,
        binding: &str,
    ) -> Result<()> {
        self.tx(|sql| {
            let row = Self::outbox(sql, delivery_id)?;
            let query = format!(
                "UPDATE outbox SET state = '{state}', updated_at = ? WHERE delivery_id = ? AND \
                 state IN {from}"
            );
            if sql.execute(&query, params![self.iso(), delivery_id])? != 1 {
                return Err(DecisionError::rule("bad_transition"));
            }
            sql.execute(
                "UPDATE channel_bindings SET state = ?, updated_at = ? WHERE id = ?",
                params![binding, self.iso(), row.binding_id],
            )?;
            Ok(())
        })
    }

    /// Without a receipt after a timeout or an ambiguous error: the binding stays in quarantine
    /// until it is reconciled. Only from `sending`.
    pub fn mark_delivery_uncertain(&self, delivery_id: &str) -> Result<()> {
        self.close_delivery(delivery_id, "uncertain", "('sending')", "quarantined")
    }

    /// A proven failure: the provider accepted nothing. An `uncertain` delivery never passes to
    /// `failed` this way.
    pub fn mark_delivery_failed(&self, delivery_id: &str) -> Result<()> {
        self.close_delivery(delivery_id, "failed", "('reserved','sending')", "closed")
    }

    /// The way out of `uncertain` with the evidence of a trusted adapter: the native receipt, or
    /// conclusive proof that nothing was sent (`None`). A search without results is not that proof.
    pub async fn reconcile_delivery(
        &self,
        delivery_id: &str,
        found: Option<&NativeReceipt>,
    ) -> Result<()> {
        match found {
            Some(native) => self.finish_sent(delivery_id, native, "('uncertain')").await,
            None => self.close_delivery(delivery_id, "failed", "('uncertain')", "closed"),
        }
    }

    /// Bindings of a request, one per destination.
    pub fn bindings_of(&self, request_id: &str) -> Result<Vec<Binding>> {
        self.with(|sql| {
            let mut statement = sql.prepare(
                "SELECT * FROM channel_bindings WHERE request_id = ? ORDER BY created_at",
            )?;
            let rows = statement.query_map([request_id], |row| {
                Ok(Binding {
                    id: row.get("id")?,
                    integration: row.get("integration")?,
                    account: row.get("account")?,
                    conversation: row.get("conversation")?,
                    team: row.get("team")?,
                    remote_user: row.get("remote_user")?,
                    delivery_ref: row.get("delivery_ref")?,
                    state: row.get("state")?,
                    delivery_state: "reserved".to_owned(),
                    correlations: Vec::new(),
                    native_ids: Vec::new(),
                    released_by_owner: false,
                })
            })?;
            let mut bindings = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            for binding in &mut bindings {
                let sent = every(
                    sql,
                    "SELECT * FROM outbox WHERE binding_id = ?",
                    [&binding.id],
                    OutboxRow::read,
                )?;
                for row in &sent {
                    let query = "SELECT 1 FROM delivery_releases WHERE delivery_id = ?";
                    binding.released_by_owner |= hit(sql, query, [&row.delivery_id])?;
                    binding.correlations.push(row.correlation.clone());
                    let native = row.native_id.clone().filter(|id| !id.is_empty());
                    binding.native_ids.extend(native);
                    binding.delivery_state.clone_from(&row.state);
                }
            }
            Ok(bindings)
        })
    }

    pub fn request_of_binding(&self, binding_id: &str) -> Result<Option<String>> {
        self.with(|sql| {
            find(
                sql,
                "SELECT request_id FROM channel_bindings WHERE id = ?",
                [binding_id],
                first_text,
            )
        })
    }

    pub fn run_of_request(&self, request_id: &str) -> Result<Option<String>> {
        self.with(|sql| {
            find(
                sql,
                "SELECT run_id FROM decision_requests WHERE request_id = ?",
                [request_id],
                first_text,
            )
        })
    }

    pub fn request_of_intent(&self, intent_id: &str) -> Result<Option<String>> {
        Ok(self.intent(intent_id)?.map(|intent| intent.request_id))
    }

    /// Active bindings with an open request, whose threads the poll of replies looks at.
    pub fn open_bindings(&self, integration: &str) -> Result<Vec<OpenBinding>> {
        self.with(|sql| {
            every(
                sql,
                "SELECT b.id AS binding_id, r.request_id AS request_id, b.account AS account FROM \
                 channel_bindings b JOIN decision_requests r ON r.request_id = b.request_id WHERE \
                 r.state = 'open' AND b.state = 'active' AND b.integration = ?",
                [integration],
                |row| {
                    Ok(OpenBinding {
                        binding_id: row.get(0)?,
                        request_id: row.get(1)?,
                        account: row.get(2)?,
                    })
                },
            )
        })
    }

    /// Whether the message, thread, `Message-ID` or conversation belongs to the control of the hub.
    pub fn is_excluded(&self, entry: &Exclusion) -> Result<bool> {
        let key = [&entry.integration, &entry.account, &entry.native_id];
        let query = |table: &str, column: &str| {
            format!("SELECT 1 FROM {table} WHERE integration = ? AND account = ? AND {column} = ?")
        };
        self.with(|sql| match entry.kind {
            "rfc_message_id" => hit(sql, &query("outbox", "correlation"), key),
            "message" => Ok(hit(sql, &query("outbox", "native_id"), key)?
                || hit(sql, &query("inbound", "native_message_id"), key)?),
            "thread" => hit(sql, &query("outbox", "native_thread"), key),
            _ => hit(sql, &query("channel_bindings", "conversation"), key),
        })
    }

    /// Selects pending items, creates grants and intents and returns the result of an approval or a
    /// rejection already authenticated. `None` when the selection is not pending.
    fn decide(
        &self,
        sql: &Connection,
        request: &RequestRow,
        items: &[ItemRow],
        decision: &Decision<'_>,
        origin: &Origin<'_>,
    ) -> Result<Option<ConsumeResult>> {
        let Decision {
            approve,
            wanted,
            follow_ups,
        } = *decision;
        let chosen: Vec<&ItemRow> = match wanted {
            Selection::All => items
                .iter()
                .filter(|item| item.state == "pending")
                .collect(),
            Selection::Items(wanted) => {
                let mut seen = HashSet::new();
                let mut chosen = Vec::new();
                for &ordinal in wanted.iter().filter(|&&ordinal| seen.insert(ordinal)) {
                    let item = items.iter().find(|item| item.ordinal == ordinal);
                    match item.filter(|item| item.state == "pending") {
                        Some(item) => chosen.push(item),
                        None => return Ok(None),
                    }
                }
                chosen
            }
        };
        if chosen.is_empty() {
            return Ok(None);
        }
        let mut outcome = ConsumeResult {
            request_id: Some(request.request_id.clone()),
            ..ConsumeResult::default()
        };
        if !approve {
            for item in &chosen {
                self.set_item_state(sql, item, "rejected")?;
            }
            "rejected".clone_into(&mut outcome.outcome);
            outcome.rejected = Some(chosen.iter().map(|item| item.ordinal).collect());
            return Ok(Some(outcome));
        }
        let mut approved = Vec::new();
        for item in &chosen {
            if operation_live(sql, &item.effect_digest, &item.operation_key)? {
                self.set_item_state(sql, item, "blocked_uncertain")?;
                outcome.blocked_uncertain.push(item.ordinal);
                continue;
            }
            let (intent_id, at) = (new_id(), self.iso());
            self.set_item_state(sql, item, "approved")?;
            sql.execute(
                "INSERT INTO grants(request_id, item_id, integration, account, native_message_id, \
                 created_at) VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    item.request_id,
                    item.item_id,
                    origin.integration,
                    origin.account,
                    origin.native_message_id,
                    at
                ],
            )?;
            sql.execute(
                "INSERT INTO action_intents(intent_id, request_id, item_id, kind, effect, \
                 effect_digest, operation_key, generation, state, created_at, updated_at) VALUES \
                 (?, ?, ?, ?, ?, ?, ?, 0, 'pending', ?, ?)",
                params![
                    intent_id,
                    item.request_id,
                    item.item_id,
                    item.kind,
                    item.exact_effect,
                    item.effect_digest,
                    item.operation_key,
                    at,
                    at
                ],
            )?;
            approved.push(Approved {
                item_id: item.item_id.clone(),
                ordinal: item.ordinal,
                intent_id,
            });
        }
        // Grouped by project in the order the projects appear.
        let mut projects: Vec<&str> = Vec::new();
        let mut by_project: HashMap<&str, Vec<(&ItemRow, &str)>> = HashMap::new();
        for follow in follow_ups {
            let Some(item) = chosen.iter().find(|item| item.ordinal == follow.ordinal) else {
                continue;
            };
            if !approved.iter().any(|entry| entry.item_id == item.item_id)
                || hub_js::utf16_len(&follow.text) > MAX_FOLLOW_UP_CHARS
            {
                continue;
            }
            let entries = by_project.entry(&item.project_id).or_default();
            if entries.is_empty() {
                projects.push(&item.project_id);
            }
            entries.push((item, &follow.text));
        }
        for project in projects {
            let &[(item, text)] = by_project[project].as_slice() else {
                outcome.follow_ups_ambiguous += 1;
                continue;
            };
            let changed = sql.execute(
                "INSERT OR IGNORE INTO follow_ups(request_id, ordinal, project_id, text, \
                 integration, account, native_message_id, created_at) VALUES (?, ?, ?, ?, ?, ?, \
                 ?, ?)",
                params![
                    item.request_id,
                    item.ordinal,
                    item.project_id,
                    text,
                    origin.integration,
                    origin.account,
                    origin.native_message_id,
                    self.iso()
                ],
            )?;
            if changed == 1 {
                outcome.follow_ups_recorded += 1;
            } else {
                outcome.follow_ups_ignored += 1;
            }
        }
        "approved".clone_into(&mut outcome.outcome);
        outcome.approved = Some(approved);
        Ok(Some(outcome))
    }

    fn record_inbound(
        &self,
        sql: &Connection,
        origin: &Origin<'_>,
        request: Option<&str>,
        outcome: &str,
    ) -> Result<()> {
        sql.execute(
            "INSERT INTO inbound(integration, account, native_message_id, request_id, outcome, \
             received_at) VALUES (?, ?, ?, ?, ?, ?)",
            params![
                origin.integration,
                origin.account,
                origin.native_message_id,
                request,
                outcome,
                self.iso()
            ],
        )?;
        Ok(())
    }

    fn settle(
        &self,
        sql: &Connection,
        origin: &Origin<'_>,
        request: &str,
        decided: ConsumeResult,
    ) -> Result<ConsumeResult> {
        let pending = hit(
            sql,
            "SELECT 1 FROM decision_items WHERE request_id = ? AND state = 'pending'",
            [request],
        )?;
        if !pending {
            sql.execute(
                "UPDATE decision_requests SET state = 'closed', updated_at = ? WHERE request_id = \
                 ? AND state = 'open'",
                params![self.iso(), request],
            )?;
        }
        self.record_inbound(sql, origin, Some(request), &decided.outcome)?;
        Ok(decided)
    }

    fn done(
        &self,
        sql: &Connection,
        origin: &Origin<'_>,
        request: Option<&str>,
        outcome: &str,
    ) -> Result<ConsumeResult> {
        self.record_inbound(sql, origin, request, outcome)?;
        Ok(ConsumeResult {
            outcome: outcome.to_owned(),
            request_id: request.map(str::to_owned),
            ..ConsumeResult::default()
        })
    }

    /// Why a request no longer takes a decision, if so.
    fn closed_outcome(&self, sql: &Connection, row: &RequestRow) -> Result<Option<&'static str>> {
        Ok(match row.state.as_str() {
            "expired" => Some("expired"),
            "revoked" => Some("revoked"),
            "superseded" => Some("superseded"),
            "closed" => Some("no_open_request"),
            "locked" => Some("locked"),
            _ if row.expires_at <= self.iso() => {
                self.close_request(sql, row, "expired", "expired")?;
                Some("expired")
            }
            _ => None,
        })
    }

    /// Approval or rejection of the owner from the app: no code or channel, the authority is the
    /// exact digest the person saw. Rejecting needs no digest.
    pub fn consume_owner(&self, input: &OwnerInput) -> Result<ConsumeResult> {
        self.tx(|sql| {
            let row = request(sql, &input.request_id)?;
            let message = format!("owner:{}", new_id());
            let origin = Origin {
                integration: "owner_ui",
                account: &row.owner_id,
                native_message_id: &message,
            };
            let id = Some(row.request_id.as_str());
            if let Some(outcome) = self.closed_outcome(sql, &row)? {
                return self.done(sql, &origin, id, outcome);
            }
            if input.approve && input.digest.as_ref() != Some(&row.canonical_digest) {
                return self.done(sql, &origin, id, "digest_mismatch");
            }
            let items = items_of(sql, &row.request_id)?;
            let wanted = Selection::Items(input.ordinals.clone());
            let decision = Decision {
                approve: input.approve,
                wanted: &wanted,
                follow_ups: &[],
            };
            let decided = self.decide(sql, &row, &items, &decision, &origin)?;
            match decided {
                Some(decided) => self.settle(sql, &origin, &row.request_id, decided),
                None => self.done(sql, &origin, id, "bad_selection"),
            }
        })
    }

    /// Consumes a reply already checked against its binding. The request comes from the binding,
    /// so a reply to a previous revision does not approve the current one; a duplicate returns
    /// without a second intent.
    pub fn consume_reply(&self, input: &ReplyInput) -> Result<ConsumeResult> {
        self.tx(|sql| {
            let seen = find(
                sql,
                "SELECT request_id FROM inbound WHERE integration = ? AND account = ? AND \
                 native_message_id = ?",
                [&input.integration, &input.account, &input.native_message_id],
                |row| row.get::<_, Option<String>>(0),
            )?;
            if let Some(request_id) = seen {
                return Ok(ConsumeResult {
                    outcome: "duplicate".to_owned(),
                    request_id: request_id.filter(|id| !id.is_empty()),
                    ..ConsumeResult::default()
                });
            }
            let origin = Origin {
                integration: &input.integration,
                account: &input.account,
                native_message_id: &input.native_message_id,
            };
            let binding = find(
                sql,
                "SELECT request_id FROM channel_bindings WHERE id = ? AND state = 'active' AND \
                 integration = ? AND account = ?",
                [&input.binding_id, &input.integration, &input.account],
                first_text,
            )?;
            let Some(binding) = binding else {
                return self.done(sql, &origin, None, "binding_unavailable");
            };
            let row = request(sql, &binding)?;
            let id = Some(row.request_id.as_str());
            if let Some(outcome) = self.closed_outcome(sql, &row)? {
                // A channel reply tells no difference between revoked and superseded.
                let outcome = if outcome == "superseded" {
                    "revoked"
                } else {
                    outcome
                };
                return self.done(sql, &origin, id, outcome);
            }
            if matches!(input.parsed, ParsedReply::Unrecognized(_)) {
                return self.done(sql, &origin, id, "unrecognized");
            }
            let since = self.now_ms() - ACCOUNT_FAILURE_WINDOW_MS;
            let failures: i64 = sql.query_row(
                "SELECT COUNT(*) AS n FROM reply_failures WHERE integration = ? AND account = ? \
                 AND at > ?",
                params![input.integration, input.account, since],
                |row| row.get(0),
            )?;
            if failures >= ACCOUNT_FAILURE_LIMIT {
                return self.done(sql, &origin, id, "rate_limited");
            }
            let code = match &input.parsed {
                ParsedReply::Approve { code, .. } | ParsedReply::Revise { code, .. } => Some(code),
                ParsedReply::Reject { code, .. } => code.as_ref(),
                ParsedReply::Unrecognized(_) => None,
            };
            if let Some(code) = code {
                let expected = code_hmac(self.options.key.expose(), &row.owner_id, code);
                if !same_hmac(&row.code_hmac, &expected) {
                    let attempts = row.failed_attempts + 1;
                    let locked = attempts >= MAX_FAILED_ATTEMPTS;
                    sql.execute(
                        "INSERT INTO reply_failures(integration, account, at) VALUES (?, ?, ?)",
                        params![input.integration, input.account, self.now_ms()],
                    )?;
                    sql.execute(
                        "UPDATE decision_requests SET failed_attempts = ?, state = ?, updated_at \
                         = ? WHERE request_id = ?",
                        params![
                            attempts,
                            if locked { "locked" } else { "open" },
                            self.iso(),
                            row.request_id
                        ],
                    )?;
                    let outcome = if locked { "locked" } else { "invalid_code" };
                    return self.done(sql, &origin, id, outcome);
                }
            }
            let items = items_of(sql, &row.request_id)?;
            let decided = match &input.parsed {
                ParsedReply::Revise { ordinal, value, .. } => {
                    let target = items.iter().find(|item| item.ordinal == *ordinal);
                    if target.is_none_or(|item| item.state != "pending") {
                        return self.done(sql, &origin, id, "bad_selection");
                    }
                    let mut outcome = self.done(sql, &origin, id, "revision_requested")?;
                    outcome.revision = Some((*ordinal, value.clone()));
                    return Ok(outcome);
                }
                ParsedReply::Approve {
                    items: wanted,
                    follow_ups,
                    ..
                } => {
                    let decision = Decision {
                        approve: true,
                        wanted,
                        follow_ups,
                    };
                    self.decide(sql, &row, &items, &decision, &origin)?
                }
                ParsedReply::Reject { items: wanted, .. } => {
                    let decision = Decision {
                        approve: false,
                        wanted,
                        follow_ups: &[],
                    };
                    self.decide(sql, &row, &items, &decision, &origin)?
                }
                ParsedReply::Unrecognized(_) => None,
            };
            match decided {
                Some(decided) => self.settle(sql, &origin, &row.request_id, decided),
                None => self.done(sql, &origin, id, "bad_selection"),
            }
        })
    }

    /// A new revision with the expired items that never reached the executor. The previous one
    /// turns `superseded` and the new one has its own code.
    pub fn repropose_request(
        &self,
        request_id: &str,
        expires_at: &str,
    ) -> Result<(String, i64, usize)> {
        self.tx(|sql| {
            let old = request(sql, request_id)?;
            let refused = || DecisionError::rule("not_reproposable");
            if old.state != "expired" {
                return Err(refused());
            }
            let mut eligible = Vec::new();
            for item in items_of(sql, request_id)? {
                if item.state == "expired"
                    && !hit(
                        sql,
                        "SELECT 1 FROM action_intents WHERE request_id = ? AND item_id = ?",
                        [request_id, &item.item_id],
                    )?
                    && !operation_live(sql, &item.effect_digest, &item.operation_key)?
                {
                    eligible.push(item);
                }
            }
            if eligible.is_empty() {
                return Err(refused());
            }
            let next: Vec<NewItem> = eligible.iter().map(NewItem::copy).collect();
            let latest: Option<i64> = sql.query_row(
                "SELECT MAX(revision) AS r FROM decision_requests WHERE run_id = ?",
                [&old.run_id],
                |row| row.get(0),
            )?;
            let (revision, id) = (latest.unwrap_or(old.revision) + 1, new_id());
            sql.execute(
                "UPDATE decision_requests SET state = 'superseded', updated_at = ? WHERE \
                 request_id = ?",
                params![self.iso(), request_id],
            )?;
            for item in &eligible {
                self.set_item_state(sql, item, "superseded")?;
            }
            self.insert_request(
                sql,
                &NewRequest {
                    request_id: &id,
                    owner_id: &old.owner_id,
                    run_id: &old.run_id,
                    artifact_id: &old.artifact_id,
                    revision,
                    project_ids: old.project_ids.clone(),
                    expires_at,
                    items: &next,
                },
            )?;
            Ok((id, revision, next.len()))
        })
    }

    /// Open requests waiting for the person: identifiers, counts and dates only.
    pub fn awaiting_reply(&self) -> Result<Vec<Awaiting>> {
        self.with(|sql| {
            let mut statement = sql.prepare(
                "SELECT r.request_id, r.run_id, r.project_ids, r.created_at, r.expires_at, \
                 COUNT(i.item_id) AS pending FROM decision_requests r JOIN decision_items i ON \
                 i.request_id = r.request_id AND i.state = 'pending' WHERE r.state = 'open' AND \
                 r.expires_at > ? GROUP BY r.request_id ORDER BY r.created_at",
            )?;
            let rows = statement.query_map([self.iso()], |row| {
                let projects: String = row.get(2)?;
                Ok((
                    Awaiting {
                        request_id: row.get(0)?,
                        run_id: row.get(1)?,
                        project_ids: JsValue::Null,
                        created_at: row.get(3)?,
                        expires_at: row.get(4)?,
                        pending: row.get(5)?,
                    },
                    projects,
                ))
            })?;
            rows.map(|row| {
                let (mut awaiting, projects) = row?;
                awaiting.project_ids = parsed_json(&projects)?;
                Ok(awaiting)
            })
            .collect()
        })
    }

    /// Items an expired request left without dispatching since `since`. No operation with a live or
    /// uncertain intent, nor anything a newer request took again; of several copies of one
    /// operation the newest stays.
    pub fn carryover_items(&self, since: &str, limit: usize) -> Result<Vec<Carryover>> {
        self.with(|sql| {
            let rows = every(
                sql,
                "SELECT i.*, r.run_id, r.created_at AS request_created_at, r.expires_at FROM \
                 decision_items i JOIN decision_requests r ON r.request_id = i.request_id LEFT JOIN action_intents a ON \
                 a.request_id = i.request_id AND a.item_id = i.item_id WHERE r.expires_at >= ? \
                 AND r.expires_at <= ? AND ((i.state = 'expired' AND a.intent_id IS NULL) OR \
                 (i.state = 'approved' AND a.state = 'rejected_before_dispatch' AND a.error_code \
                 = 'expired')) ORDER BY r.created_at DESC, i.ordinal",
                [since, &self.iso()],
                |row| {
                    let item = ItemRow::read(row)?;
                    let run: String = row.get("run_id")?;
                    let created: String = row.get("request_created_at")?;
                    let expires: String = row.get("expires_at")?;
                    Ok((item, run, created, expires))
                },
            )?;
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for (item, run_id, created, expires_at) in rows {
                if !seen.insert(item.operation_key.clone())
                    || operation_live(sql, &item.effect_digest, &item.operation_key)?
                    || hit(
                        sql,
                        "SELECT 1 FROM decision_items o JOIN decision_requests q ON q.request_id \
                         = o.request_id WHERE o.operation_key = ? AND q.created_at > ? AND \
                         o.state <> 'superseded'",
                        [&item.operation_key, &created],
                    )?
                {
                    continue;
                }
                out.push(Carryover {
                    effect: parsed_json(&item.exact_effect)?,
                    request_id: item.request_id,
                    run_id,
                    ordinal: item.ordinal,
                    kind: item.kind,
                    project_id: item.project_id,
                    summary: item.summary,
                    operation_key: item.operation_key,
                    expires_at,
                });
                if out.len() >= limit {
                    break;
                }
            }
            Ok(out)
        })
    }

    /// The decision of the person to retry an uncertain delivery: it turns `failed` and its binding
    /// closes. The previous message may have arrived.
    pub fn close_uncertain_deliveries(&self, request_id: &str, integration: &str) -> Result<usize> {
        self.tx(|sql| {
            let rows = every(
                sql,
                "SELECT * FROM outbox WHERE request_id = ? AND integration = ? AND state = \
                 'uncertain'",
                [request_id, integration],
                OutboxRow::read,
            )?;
            for row in &rows {
                sql.execute(
                    "UPDATE outbox SET state = 'failed', updated_at = ? WHERE delivery_id = ?",
                    params![self.iso(), row.delivery_id],
                )?;
                sql.execute(
                    "UPDATE channel_bindings SET state = 'closed', updated_at = ? WHERE id = ?",
                    params![self.iso(), row.binding_id],
                )?;
                sql.execute(
                    "INSERT OR IGNORE INTO delivery_releases(delivery_id, released_at, reason) \
                     VALUES (?, ?, 'released_by_owner')",
                    params![row.delivery_id, self.iso()],
                )?;
            }
            Ok(rows.len())
        })
    }

    /// Kind, state and canonical effect of an item, for the app to show or correct.
    pub fn item_effect(
        &self,
        request_id: &str,
        ordinal: i64,
    ) -> Result<Option<(String, String, JsValue)>> {
        self.with(|sql| {
            let row = find(
                sql,
                "SELECT * FROM decision_items WHERE request_id = ? AND ordinal = ?",
                params![request_id, ordinal],
                ItemRow::read,
            )?;
            row.map(|row| Ok((row.kind, row.state, parsed_json(&row.exact_effect)?)))
                .transpose()
        })
    }

    pub fn intent(&self, intent_id: &str) -> Result<Option<IntentRow>> {
        self.with(|sql| intent(sql, intent_id))
    }

    pub fn pending_intents(&self) -> Result<Vec<IntentRow>> {
        self.with(|sql| {
            every(
                sql,
                "SELECT * FROM action_intents WHERE state = 'pending' ORDER BY created_at",
                [],
                IntentRow::read,
            )
        })
    }

    /// Why an intent can no longer advance towards dispatch.
    fn gate(&self, sql: &Connection, intent: &IntentRow) -> Result<Option<&'static str>> {
        let row = request(sql, &intent.request_id)?;
        if matches!(row.state.as_str(), "revoked" | "superseded") {
            return Ok(Some("revoked"));
        }
        if row.state == "expired" || row.expires_at <= self.iso() {
            return Ok(Some("expired"));
        }
        let state = find(
            sql,
            "SELECT state FROM decision_items WHERE request_id = ? AND item_id = ?",
            [&intent.request_id, &intent.item_id],
            first_text,
        )?;
        Ok((state.as_deref() != Some("approved")).then_some("item_not_approved"))
    }

    /// Claims an intent with fencing: only whoever presents the current generation advances, and
    /// the generation grows on each claim.
    pub fn claim_intent(&self, intent_id: &str, expected: i64) -> Result<Claim> {
        self.tx(|sql| {
            let refused = |code: &str| Ok(Claim::Rejected(code.to_owned()));
            let Some(mut row) = intent(sql, intent_id)? else {
                return refused("intent_not_found");
            };
            if row.generation != expected {
                return refused("stale_generation");
            }
            if !matches!(row.state.as_str(), "pending" | "prepared") {
                return refused(&format!("state_{}", row.state));
            }
            if let Some(why) = self.gate(sql, &row)? {
                self.reject(sql, &row, why)?;
                return refused(why);
            }
            let generation = row.generation + 1;
            sql.execute(
                "UPDATE action_intents SET state = 'prepared', generation = ?, updated_at = ? \
                 WHERE intent_id = ?",
                params![generation, self.iso(), intent_id],
            )?;
            "prepared".clone_into(&mut row.state);
            row.generation = generation;
            Ok(Claim::Claimed {
                intent: Box::new(row),
                generation,
            })
        })
    }

    /// Checks again request, item, expiry and generation and stores `dispatching` before the
    /// network or a process is used. Answers `ok`, `stale`, `duplicate_effect`, `revoked` or
    /// `expired`.
    pub fn mark_dispatching(&self, intent_id: &str, generation: i64) -> Result<&'static str> {
        self.tx(|sql| {
            let row = intent(sql, intent_id)?
                .filter(|row| row.generation == generation && row.state == "prepared");
            let Some(row) = row else {
                return Ok("stale");
            };
            if let Some(why) = self.gate(sql, &row)? {
                self.reject(sql, &row, why)?;
                return Ok(if why == "expired" {
                    "expired"
                } else {
                    "revoked"
                });
            }
            let changed = sql.execute(
                "UPDATE action_intents SET state = 'dispatching', updated_at = ? WHERE intent_id \
                 = ? AND generation = ? AND state = 'prepared'",
                params![self.iso(), intent_id, generation],
            );
            match changed {
                Err(error) if error.to_string().to_ascii_uppercase().contains("UNIQUE") => {
                    Ok("duplicate_effect")
                }
                Err(error) => Err(error.into()),
                Ok(1) => {
                    self.mark(&row.request_id, &row.item_id);
                    Ok("ok")
                }
                Ok(_) => Ok("stale"),
            }
        })
    }

    /// A failure before dispatch returns the intent to `state` (`pending` or
    /// `rejected_before_dispatch`) for another claim.
    pub fn release_intent(
        &self,
        intent_id: &str,
        generation: i64,
        error_code: &str,
        state: &str,
    ) -> Result<()> {
        self.with(|sql| {
            sql.execute(
                "UPDATE action_intents SET state = ?, error_code = ?, updated_at = ? WHERE \
                 intent_id = ? AND generation = ? AND state = 'prepared'",
                params![state, error_code, self.iso(), intent_id, generation],
            )?;
            if let Some(row) = intent(sql, intent_id)? {
                self.mark(&row.request_id, &row.item_id);
            }
            Ok(())
        })
    }

    pub fn complete_intent(
        &self,
        intent_id: &str,
        generation: i64,
        receipt: &Completion,
    ) -> Result<bool> {
        self.with(|sql| {
            let changed = sql.execute(
                "UPDATE action_intents SET state = ?, remote_ref = ?, result_digest = ?, \
                 error_code = ?, updated_at = ? WHERE intent_id = ? AND generation = ? AND state = \
                 'dispatching'",
                params![
                    receipt.state,
                    receipt.remote_ref,
                    receipt.result_digest,
                    receipt.error_code,
                    self.iso(),
                    intent_id,
                    generation
                ],
            )?;
            if let Some(row) = intent(sql, intent_id)? {
                self.mark(&row.request_id, &row.item_id);
            }
            Ok(changed == 1)
        })
    }

    /// Recovery after a failure: a `dispatching` intent turns `uncertain`, a `prepared` one goes
    /// back to `pending` and a `sending` delivery turns `uncertain` with its binding in quarantine.
    pub fn recover(&self) -> Result<Recovered> {
        self.tx(|sql| {
            let at = self.iso();
            let in_state = |state: &str| {
                every(
                    sql,
                    "SELECT * FROM action_intents WHERE state = ?",
                    [state],
                    IntentRow::read,
                )
            };
            let (dispatching, prepared) = (in_state("dispatching")?, in_state("prepared")?);
            sql.execute(
                "UPDATE action_intents SET state = 'uncertain', error_code = 'interrupted', \
                 updated_at = ? WHERE state = 'dispatching'",
                [&at],
            )?;
            sql.execute(
                "UPDATE action_intents SET state = 'pending', updated_at = ? WHERE state = \
                 'prepared'",
                [&at],
            )?;
            for row in dispatching.iter().chain(&prepared) {
                self.mark(&row.request_id, &row.item_id);
            }
            let sending = every(
                sql,
                "SELECT * FROM outbox WHERE state = 'sending'",
                [],
                OutboxRow::read,
            )?;
            for row in &sending {
                sql.execute(
                    "UPDATE outbox SET state = 'uncertain', updated_at = ? WHERE delivery_id = ? \
                     AND state = 'sending'",
                    params![at, row.delivery_id],
                )?;
                sql.execute(
                    "UPDATE channel_bindings SET state = 'quarantined', updated_at = ? WHERE id = ?",
                    params![at, row.binding_id],
                )?;
            }
            Ok(Recovered {
                uncertain: dispatching.len(),
                reopened: prepared.len(),
                deliveries: sending.len(),
            })
        })
    }

    /// Marks every item to send its public state again.
    pub fn resync_mirror(&self) -> Result<()> {
        let keys = self.with(|sql| {
            every(
                sql,
                "SELECT request_id, item_id FROM decision_items",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
        })?;
        for (request, item) in keys {
            self.mark(&request, &item);
        }
        Ok(())
    }

    fn mirrored(&self, request_id: &str, item_id: &str) -> Result<Option<PublicState>> {
        self.with(|sql| {
            let key = [request_id, item_id];
            let item = find(
                sql,
                "SELECT * FROM decision_items WHERE request_id = ? AND item_id = ?",
                key,
                ItemRow::read,
            )?;
            let row = find(
                sql,
                "SELECT * FROM decision_requests WHERE request_id = ?",
                [request_id],
                RequestRow::read,
            )?;
            let (Some(item), Some(row)) = (item, row) else {
                return Ok(None);
            };
            let dispatch = find(
                sql,
                "SELECT * FROM action_intents WHERE request_id = ? AND item_id = ?",
                key,
                IntentRow::read,
            )?;
            let state = match &dispatch {
                Some(intent) => match intent.state.as_str() {
                    "dispatching" => "dispatching",
                    "succeeded" => "succeeded",
                    "uncertain" => "uncertain",
                    "rejected_before_dispatch" => "rejected",
                    _ => "approved",
                },
                None => match item.state.as_str() {
                    "pending" => "proposed",
                    "approved" => "approved",
                    "rejected" => "rejected",
                    "superseded" => "superseded",
                    "blocked_uncertain" => "uncertain",
                    _ => "expired",
                },
            };
            Ok(Some(PublicState {
                run_id: row.run_id,
                ordinal: item.ordinal,
                kind: item.kind,
                effect_digest: item.effect_digest,
                state,
            }))
        })
    }

    /// Publishes the state per item. What fails stays pending for the next attempt.
    pub async fn flush_mirror(&self) -> Result<()> {
        let keys = locked(&self.dirty).clone();
        let Some(sink) = &self.options.public_state else {
            locked(&self.dirty).clear();
            return Ok(());
        };
        for key in keys {
            let sent = match self.mirrored(&key.0, &key.1)? {
                Some(entry) => sink.set(entry).await.is_ok(),
                None => true,
            };
            if sent {
                locked(&self.dirty).retain(|other| *other != key);
            }
        }
        Ok(())
    }
}
