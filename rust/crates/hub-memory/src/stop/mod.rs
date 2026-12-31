//! The stop of the whole hub, for an update or because the person leaves. Who coordinates a team
//! is told first and says when its agents can stop; then a copy is made, the agents stop and the
//! door closes. What was agreed is kept, so that another start goes on or undoes it.

mod advance;
mod doors;
pub mod drain;
mod record;
pub mod update;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::JsValue;
use hub_store::{Param, Transaction};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::task::AbortHandle;

use crate::agents::access::iso;
use crate::agents::chat::Chat;
use crate::agents::room::Asker;
use crate::agents::teams::runtime::Runtime;
use crate::agents::teams::stopping::Snapshot;
use crate::caller::AgentContext;
use crate::cancel::CancelHandle;
use crate::data::{js, new_id};
use crate::error::Result;
use crate::module::Reply;
use crate::service::Wiring;
use crate::service::admission::Admission;
use crate::service::backups::Backups;
use crate::sql::{flag, text};
use crate::store::Store;
use crate::system::StopConfirmation;
use advance::Copied;
use drain::{Acquired, Drain};
use record::{Cause, Stop};

/// For the coordinators to answer.
const DEADLINE_MS: i64 = 30 * 60_000;
/// After that, for a person who leaves.
const GRACE_MS: i64 = 15 * 60_000;
/// A stop that nobody takes from here on is undone.
const READY_MS: i64 = 15 * 60_000;
const RENEW_MS: i64 = 5 * 60_000;
const LOOK_AT_DRAIN_MS: i64 = 60_000;
const LOOK_AT_CANCEL_MS: i64 = 2_000;
const LEAST_WAIT_MS: i64 = 1_000;
const AGAIN: Duration = Duration::from_secs(5);

/// What the desktop says of the start of this process.
#[derive(Clone, Debug, Default)]
pub struct Arrival {
    /// The update that started it.
    pub transaction: Option<String>,
    /// The request of a stop that it no longer follows.
    pub previous_stop: Option<String>,
}

/// A copy in course, or made and not written yet.
struct Copy {
    id: String,
    cancel: Arc<CancelHandle>,
    made: Option<Copied>,
}

/// What this process has in its hands. One request at a time changes it.
#[derive(Default)]
struct Held {
    /// The process ends: nothing is looked at again.
    ended: bool,
    /// With what the admission was closed.
    gate: Option<String>,
    /// Whether the drain works for a stop.
    drains: bool,
    timer: Option<AbortHandle>,
    copies: HashMap<String, Copy>,
    /// Why, for each one that could not be cancelled yet.
    cancelling: HashMap<String, String>,
}

pub struct Stops {
    store: Store,
    chat: Chat,
    fleet: Arc<Runtime>,
    backups: Arc<Backups>,
    drain: Arc<Drain>,
    arrival: Arrival,
    boot: String,
    held: Mutex<Held>,
    own: OnceLock<Weak<Self>>,
}

fn missing() -> ContractError {
    ContractError::new(404, "La parada coordinada no existe.")
}

fn conflict(is: bool, message: &str) -> Result<(), ContractError> {
    check(is, message, 409)
}

impl Stops {
    pub fn new(chat: Chat, fleet: Arc<Runtime>, wiring: &Wiring) -> Arc<Self> {
        let own = Arc::new(Self {
            store: wiring.store.clone(),
            chat,
            fleet,
            backups: wiring.backups.clone(),
            drain: wiring.drain.clone(),
            arrival: wiring.arrival.clone(),
            boot: new_id(),
            held: Mutex::default(),
            own: OnceLock::new(),
        });
        let _ = own.own.set(Arc::downgrade(&own));
        own
    }

    fn now(&self) -> i64 {
        self.store.context.clock.now_ms()
    }

    fn admission(&self) -> &Arc<Admission> {
        self.backups.admission()
    }

    fn log(&self, stop: &str, event: &str, fields: &[(&str, JsValue)]) {
        let mut all = vec![("stop_id", js(stop)), ("boot_id", js(self.boot.as_str()))];
        all.extend(fields.iter().cloned());
        self.store.context.log.event("hub_stop", event, &all);
    }

    async fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        crate::sql::write(&self.store.context.db, work).await
    }

    async fn update(&self, query: &'static str, params: Vec<Param>) -> Result<()> {
        self.store.context.db.query_writer(query, params).await?;
        Ok(())
    }

    async fn find(&self, id: &str) -> Result<Stop> {
        let id = id.to_owned();
        let stop = self.store.read(move |sql| record::find(sql, &id)).await?;
        Ok(stop.ok_or_else(missing)?)
    }

    async fn active(&self) -> Result<Option<Stop>> {
        self.store.read(record::active).await
    }

    /// Whether the drain that this process uses for a stop still has the door closed.
    fn drain(&self, held: &Held) -> Option<&Arc<Drain>> {
        held.drains.then_some(&self.drain)
    }

    fn is_committed(&self, held: &Held, stop: &Stop) -> bool {
        let (drain, lease) = (self.drain(held), stop.lease());
        drain
            .zip(lease)
            .is_some_and(|(drain, lease)| drain.is_committed(&lease))
    }

    fn holds_lease(&self, held: &Held, stop: &Stop) -> bool {
        let (drain, lease) = (self.drain(held), stop.lease());
        drain
            .zip(lease)
            .is_some_and(|(drain, lease)| drain.confirm(&lease).is_some())
    }

    fn drain_waits(&self, held: &Held) -> bool {
        self.drain(held).is_some_and(|drain| drain.is_pending())
    }

    /// Whether the door that the drain should have closed is no longer its own.
    fn is_drain_lost(&self, held: &Held, stop: &Stop) -> bool {
        stop.is_draining()
            && match stop.text("drain_lease") {
                Some(_) => !self.holds_lease(held, stop),
                None => !self.drain_waits(held),
            }
    }

    /// Goes on with what the previous process left, or undoes it.
    async fn initialize(&self) -> Result<()> {
        let mut held = self.held.lock().await;
        let Some(stop) = self.active().await? else {
            return Ok(());
        };
        let id = stop.id().to_owned();
        if stop.is(&["applied"]) {
            return self.arrive(&stop).await;
        }
        let abandoned = self.arrival.previous_stop.is_some()
            && self.arrival.previous_stop.as_deref() == stop.text("source_id");
        // A copy without a receipt was of the previous process and nobody ends it.
        let cannot = stop.text("backup_id").is_none();
        if cannot || !stop.is_update() || self.arrival.transaction.is_some() || abandoned {
            return self.cancel_inherited(&held, stop).await;
        }
        let mut stop = stop;
        if stop.is_draining() {
            let recovered = "UPDATE hub_stops SET \
                             gate_owner=NULL,last_error_code='drain_owner_recovered',\
                             last_error_detail='El core anterior terminó; se reconstruyó el cierre \
                             con un token nuevo.',updated_at=now() WHERE id=$1";
            self.update(recovered, vec![id.as_str().into()]).await?;
            stop = self.find(&id).await?;
        }
        if stop.is(&["waiting_members", "stopping_fleet", "ready"]) {
            self.ensure_gate(&mut held, &stop).await?;
        }
        self.advance(&mut held, &id).await?;
        self.arm(&mut held, &self.find(&id).await?);
        Ok(())
    }

    /// An applied stop ends with the start of the version that it was for.
    async fn arrive(&self, stop: &Stop) -> Result<()> {
        let id = stop.id().to_owned();
        let applied = stop.text("apply_transaction_id").map(str::to_owned);
        if !stop.is_update() {
            return match stop.text("apply_boot_id") == Some(&self.boot) {
                true => Ok(()),
                false => self.resume(stop).await,
            };
        }
        let Some(started) = self.arrival.transaction.clone() else {
            let payload = json!({ "transaction_id": applied });
            let fields = [("transaction_id", js(applied))];
            let kind = "startup_tx_from_stop";
            let of = id.clone();
            self.write(move |sql| record::event(sql, &of, kind, payload))
                .await?;
            self.log(&id, kind, &fields);
            return Ok(());
        };
        if applied.as_ref() != Some(&started) {
            let code = "resume_transaction_mismatch";
            let of = id.clone();
            let detail = "La actualización aplicada no coincide con la transacción de arranque; \
                          se conserva la evidencia.";
            self.write(move |sql| record::fail(sql, &of, code, detail))
                .await?;
            let fields = [
                ("error_code", js(code)),
                ("startup_transaction", js(started)),
            ];
            self.log(&id, "blocked", &fields);
        }
        Ok(())
    }

    async fn cancel_inherited(&self, held: &Held, stop: Stop) -> Result<()> {
        let own = held.gate.is_some() || held.drains || held.timer.is_some();
        let message = "La parada pertenece al arranque actual.";
        conflict(
            !own && stop.text("apply_boot_id") != Some(&self.boot),
            message,
        )?;
        let is_open = !self.admission().is_closed();
        let id = stop.id().to_owned();
        self.write(move |sql| {
            let own = |name: &str| Param::from(stop.text(name).map(str::to_owned));
            let ended = sql.query(
                "UPDATE hub_stops SET state='cancelled',terminal_reason='core_restarted',\
                 gate_owner=NULL,drain_lease=NULL,drain_generation=NULL,drain_boot_id=NULL,\
                 updated_at=now() WHERE id=$1 AND source_id=$2 AND reason=$3 AND state=$4 AND \
                 state NOT IN ('applied','cancelled','resumed','postponed') AND apply_boot_id IS \
                 NULL AND drain_boot_id IS $5 RETURNING id",
                &["id", "source_id", "reason", "state", "drain_boot_id"].map(own),
            )?;
            let message = "Cambió la identidad de la parada anterior.";
            conflict(ended.len() == 1, message)?;
            withdraw(sql, stop.id(), "cancelled")?;
            let payload = json!({ "reason": "core_restarted", "reopened": is_open });
            record::event(sql, stop.id(), "cancelled", payload)
        })
        .await?;
        self.fleet.end_stop(&id);
        self.chat.changed();
        self.log(&id, "cancelled", &[("reason", js("core_restarted"))]);
        Ok(())
    }

    /// Goes on, sees to the next time and answers how it is.
    async fn go_on(&self, held: &mut Held, id: &str) -> Result<Value> {
        self.advance(held, id).await?;
        self.arm(held, &self.find(id).await?);
        self.view(held, id).await
    }

    async fn request(
        &self,
        source: &str,
        reason: &'static str,
        version: Option<&str>,
    ) -> Result<Value> {
        let held = &mut *self.held.lock().await;
        let now = self.now();
        let of = source.to_owned();
        let is_update = reason == "update";
        let (known, put_off, current) = self
            .store
            .read(move |sql| {
                let put_off = match is_update {
                    true => record::put_off(sql, &iso(now))?,
                    false => None,
                };
                let known = record::of_source(sql, &of)?;
                Ok((known, put_off, record::active(sql)?))
            })
            .await?;
        if let Some(stop) = known {
            let same = stop.reason() == reason && stop.text("target_version") == version;
            conflict(same, "source_id ya pertenece a otra solicitud de parada.")?;
            return self.go_on(held, stop.id()).await;
        }
        if let Some(stop) = put_off {
            return self.view(held, stop.id()).await;
        }
        if let Some(current) = current.filter(|current| !is_update && !current.is_update()) {
            let id = current.id().to_owned();
            let previous = current.text("source_id").map(str::to_owned);
            let fields = [
                ("previous_source_id", js(previous.clone())),
                ("requested_source_id", js(source)),
            ];
            let payload = json!({
                "previous_source_id": previous,
                "requested_source_id": source,
            });
            let (of, kind) = (id.clone(), "quit_adopted");
            self.write(move |sql| record::event(sql, &of, kind, payload))
                .await?;
            self.log(&id, kind, &fields);
            return self.go_on(held, &id).await;
        }
        let id = self.begin(source, reason, version, now).await?;
        self.go_on(held, &id).await
    }

    async fn begin(
        &self,
        source: &str,
        reason: &'static str,
        version: Option<&str>,
        now: i64,
    ) -> Result<String> {
        let id = new_id();
        let deadline = now + DEADLINE_MS;
        let force = (reason == "quit").then(|| iso(deadline + GRACE_MS));
        let version = version.map(str::to_owned);
        let fields = [
            ("reason", js(reason)),
            ("target_version", js(version.clone())),
        ];
        let (of, source) = (id.clone(), source.to_owned());
        self.write(move |sql| {
            let is_free = record::active(sql)?.is_none();
            conflict(is_free, "Ya existe una parada coordinada activa.")?;
            sql.query(
                "INSERT INTO hub_stops(id,reason,source_id,target_version,state,requested_at,\
                 deadline_at,force_at,updated_at) VALUES($1,$2,$3,$4,'requested',$5,$6,$7,$5)",
                &[
                    of.as_str().into(),
                    reason.into(),
                    source.into(),
                    version.clone().into(),
                    iso(now).into(),
                    iso(deadline).into(),
                    force.into(),
                ],
            )?;
            let payload = json!({ "reason": reason, "target_version": version });
            record::event(sql, &of, "requested", payload)
        })
        .await?;
        self.log(&id, "requested", &fields);
        Ok(id)
    }

    async fn retry(&self, id: &str) -> Result<Value> {
        let held = &mut *self.held.lock().await;
        let stop = self.find(id).await?;
        let ended = stop.is_over() || stop.is(&["applied"]);
        conflict(!ended, "La parada ya terminó.")?;
        let message = "El drain ya quedó comprometido; reintentá /api/internal/hub-stop/commit.";
        conflict(!self.is_committed(held, &stop), message)?;
        if self.is_drain_lost(held, &stop) {
            self.release_drain(held, &stop).await?;
            let query = "UPDATE hub_stops SET state='waiting_members',updated_at=now() WHERE id=$1";
            self.update(query, vec![id.into()]).await?;
        }
        let of = id.to_owned();
        self.write(move |sql| {
            let query = "UPDATE hub_stops SET \
                         last_error_code=NULL,last_error_detail=NULL,updated_at=now() WHERE id=$1";
            sql.query(query, &[of.as_str().into()])?;
            record::event(sql, &of, "retry_requested", json!({}))
        })
        .await?;
        self.log(id, "retry_requested", &[]);
        self.go_on(held, id).await
    }

    async fn confirmed(&self, agent: &AgentContext, key: &str, id: &str) -> Result<Value> {
        let (agent, key) = (agent.clone(), key.to_owned());
        let who = self.chat.read(move |room| {
            room.identity(Some(Asker {
                agent: &agent,
                key: Some(&key),
            }))
        });
        let who = text(&who.await?, "id");
        let held = &mut *self.held.lock().await;
        let snapshot = self.fleet.snapshot(None).await?;
        let (of, session) = (id.to_owned(), who.clone());
        let plans = self
            .write(move |sql| confirm(sql, &of, &session, &snapshot))
            .await?;
        for plan in plans {
            let fields = [("session_id", js(who.as_str())), ("plan_id", js(plan))];
            self.log(id, "confirmed", &fields);
        }
        self.chat.changed();
        self.go_on(held, id).await
    }

    async fn cancel(&self, id: &str, reason: &str) -> Result<Value> {
        let held = &mut *self.held.lock().await;
        let stop = self.find(id).await?;
        if stop.is(&["cancelled"]) {
            return self.view(held, id).await;
        }
        let over = stop.is(&["applied", "resumed", "postponed"]);
        conflict(!over, "La parada ya no se puede cancelar.")?;
        let force = stop.at("force_at").filter(|_| !stop.is_update());
        if force.is_some_and(|force| self.now() >= force) {
            self.advance(held, id).await?;
            self.arm(held, &self.find(id).await?);
            let message = "Ya venció el plazo para cancelar el cierre forzado.";
            return Err(ContractError::new(409, message).into());
        }
        if stop.is_draining() {
            self.release_drain(held, &stop).await?;
        }
        // The first reason stays, also when another one holds the door past this answer.
        let cancelling = held.cancelling.entry(id.to_owned());
        cancelling.or_insert_with(|| reason.to_owned());
        self.advance(held, id).await?;
        let message = "La reapertura no quedó confirmada; la parada sigue activa.";
        conflict(self.find(id).await?.is(&["cancelled"]), message)?;
        self.view(held, id).await
    }

    async fn status(&self, id: Option<&str>) -> Result<Option<Value>> {
        let held = &mut *self.held.lock().await;
        let stop = match id {
            Some(id) => self.find(id).await?,
            None => match self.active().await? {
                Some(stop) => stop,
                None => return Ok(None),
            },
        };
        let id = stop.id();
        if !stop.is_over() && !stop.is(&["applied"]) {
            self.advance(held, id).await?;
        }
        self.arm(held, &self.find(id).await?);
        self.view(held, id).await.map(Some)
    }

    /// Refuses the update that does not correspond to the stop that was applied.
    fn check_arrival(&self, stop: &Stop, transaction: &str, message: &str) -> Result<()> {
        let started = self.arrival.transaction.as_deref();
        let same = stop.is_update()
            && stop.text("apply_transaction_id") == Some(transaction)
            && started.is_none_or(|started| started == transaction);
        Ok(conflict(same, message)?)
    }

    async fn applied(&self) -> Result<Option<Stop>> {
        let stop = self.active().await?;
        Ok(stop.filter(|stop| stop.is(&["applied"])))
    }

    /// Opens this process, which an update started, and ends its stop.
    async fn admit(&self, transaction: &str, boot: &str) -> Result<Result<(), &'static str>> {
        if let Some(stop) = self.applied().await? {
            let message = "La transacción de arranque no coincide con la parada aplicada; el Hub \
                           conserva el bloqueo.";
            self.check_arrival(&stop, transaction, message)?;
        }
        if let Err(reason) = self.drain.admit_startup(transaction, boot).await {
            let already = reason == "not_starting"
                && boot == self.drain.boot()
                && self.drain.is_admitted(transaction);
            if !already {
                return Ok(Err(reason));
            }
        }
        let _held = self.held.lock().await;
        if let Some(stop) = self.applied().await? {
            let message = "La admisión pertenece a otra transacción de actualización.";
            self.check_arrival(&stop, transaction, message)?;
            self.resume(&stop).await?;
        }
        Ok(Ok(()))
    }

    /// Gives the door to the drain, without opening it, and asks it for a lease.
    async fn acquire(&self, id: &str) -> Result<Acquired> {
        let held = &mut *self.held.lock().await;
        self.advance(held, id).await?;
        held.drains = true;
        let stop = self.find(id).await?;
        let cancelling = held.cancelling.contains_key(id);
        conflict(!cancelling, "La cancelación de la parada está pendiente.")?;
        let message = "La flota todavía no confirmó una parada segura.";
        conflict(stop.is(&["ready"]), message)?;
        let copied = !stop.is_update() || stop.text("backup_id").is_some();
        conflict(copied, "Falta el respaldo de la actualización.")?;
        if stop.is_draining() {
            let message = "El dueño del cierre de admisiones es ambiguo; reintentá o cancelá la \
                           parada.";
            conflict(self.drain.is_pending(), message)?;
        } else {
            self.ensure_gate(held, &stop).await?;
            let gate = held
                .gate
                .as_ref()
                .filter(|_| self.admission().is_closed())
                .ok_or_else(|| {
                    let message = "No se pudo probar el cierre de admisiones no-MCP.";
                    ContractError::new(409, message)
                })?;
            let message = "El drenaje ya pertenece a otra operación.";
            conflict(self.drain.adopt(gate), message)?;
            held.gate = None;
            let query = "UPDATE hub_stops SET gate_owner='drain',updated_at=now() WHERE id=$1 AND \
                         state='ready'";
            self.update(query, vec![id.into()]).await?;
        }
        let answer = self.drain.acquire().await;
        self.note_lease(id, &answer).await?;
        self.arm(held, &self.find(id).await?);
        Ok(answer)
    }

    async fn note_lease(&self, id: &str, answer: &Acquired) -> Result<()> {
        let of = id.to_owned();
        match answer.clone() {
            Acquired::Granted { lease, .. } => {
                #[allow(clippy::cast_precision_loss)]
                let generation = lease.generation as f64;
                let fields = [
                    ("drain_boot_id", js(lease.boot.as_str())),
                    ("generation", JsValue::Number(generation)),
                ];
                self.write(move |sql| {
                    let query = "UPDATE hub_stops SET \
                                 drain_boot_id=$2,drain_generation=$3,drain_lease=$4,\
                                 last_error_code=NULL,last_error_detail=NULL,updated_at=now() \
                                 WHERE id=$1 AND state='ready'";
                    let (boot, own) = (lease.boot.as_str(), lease.id.as_str());
                    let params = [
                        of.as_str().into(),
                        boot.into(),
                        generation.into(),
                        own.into(),
                    ];
                    sql.query(query, &params)?;
                    let payload = json!({ "boot_id": boot, "generation": lease.generation });
                    record::event(sql, &of, "lease_granted", payload)
                })
                .await?;
                self.log(id, "lease_granted", &fields);
            }
            Acquired::Refused(reasons) if reasons.iter().all(drain::Reason::converges) => {}
            Acquired::Refused(reasons) => {
                let codes: Vec<&str> = reasons.iter().map(|reason| reason.code).collect();
                let detail: Vec<Value> = reasons.iter().map(drain::Reason::json).collect();
                let detail = hub_js::stringify(&js(detail));
                let query = "UPDATE hub_stops SET \
                             state='waiting_members',gate_owner=NULL,\
                             last_error_code='drain_not_ready',last_error_detail=$2,\
                             updated_at=now() WHERE id=$1 AND state='ready'";
                self.update(query, vec![of.into(), detail.into()]).await?;
                self.log(id, "drain_refused", &[("reasons", js(codes.join(",")))]);
            }
        }
        Ok(())
    }

    /// Writes that the stop is applied and then asks the process to leave. It can be asked again
    /// after any of the two.
    async fn commit(&self, id: &str, transaction: Option<&str>) -> Result<Value> {
        let held = &mut *self.held.lock().await;
        held.drains = true;
        let mut stop = self.find(id).await?;
        let cancelling = held.cancelling.contains_key(id);
        conflict(!cancelling, "La cancelación de la parada está pendiente.")?;
        let is_applied = stop.is(&["applied"]);
        let message = "La parada no está lista para aplicar.";
        conflict(is_applied || stop.is(&["ready"]), message)?;
        let unproven = "La parada no tiene un lease verificable para aplicar.";
        let lease = stop
            .lease()
            .ok_or_else(|| ContractError::new(409, unproven))?;
        let backup = stop.text("backup_id").filter(|_| stop.is_update());
        let backup = backup.map(str::to_owned);
        let copied = !stop.is_update() || backup.is_some();
        conflict(copied, "Falta el respaldo de la actualización.")?;
        let message = "Una actualización aplicada requiere la transacción durable.";
        conflict(!stop.is_update() || transaction.is_some(), message)?;
        let same = !is_applied || stop.text("apply_transaction_id") == transaction;
        let message = "El commit reintentado pertenece a otra transacción.";
        conflict(same, message)?;
        if !self.drain.is_committed(&lease) {
            let message = "El lease de drenaje venció o ya no pertenece a este core.";
            conflict(self.drain.commit(&lease), message)?;
        }
        if !is_applied {
            let transaction = transaction.map(str::to_owned);
            let fields = [
                ("drain_boot_id", js(lease.boot.as_str())),
                ("transaction_id", js(transaction.clone())),
            ];
            let (of, boot, drain) = (id.to_owned(), self.boot.clone(), lease.boot);
            self.write(move |sql| {
                let applied = sql.query(
                    "UPDATE hub_stops SET \
                     state='applied',applied_at=now(),apply_boot_id=$2,apply_transaction_id=$3,\
                     updated_at=now() WHERE id=$1 AND state='ready' RETURNING id",
                    &[of.as_str().into(), boot.into(), transaction.clone().into()],
                )?;
                conflict(applied.len() == 1, "La parada cambió durante el commit.")?;
                let payload = json!({ "drain_boot_id": drain, "transaction_id": transaction });
                record::event(sql, &of, "applied", payload)
            })
            .await?;
            self.log(id, "applied", &fields);
            stop = self.find(id).await?;
        }
        if let Some(backup) = backup {
            self.backups.confirm_update(backup).await?;
        }
        let message = "No se pudo programar el cierre del core; reintentá el mismo commit.";
        check(self.drain.go(), message, 503)?;
        if let Some(timer) = held.timer.take() {
            timer.abort();
        }
        self.view(held, stop.id()).await
    }

    async fn resume(&self, stop: &Stop) -> Result<()> {
        let (id, stop) = (stop.id().to_owned(), stop.clone());
        let started = self.arrival.transaction.clone();
        let before = stop.text("apply_boot_id").map(str::to_owned);
        let fields = [
            ("previous_boot_id", js(before.clone())),
            ("startup_transaction", js(started.clone())),
        ];
        self.write(move |sql| {
            let id = stop.id();
            let of = "target.stop_id=$1 AND target.target_kind='coordinator'";
            for target in &record::targets(sql, of, id)? {
                record::notice(sql, &stop, target, Cause::Resumed, stop.state(), None)?;
            }
            sql.query(
                "UPDATE hub_stops SET \
                 state='resumed',resumed_at=now(),gate_owner=NULL,updated_at=now() WHERE id=$1 \
                 AND state='applied'",
                &[id.into()],
            )?;
            let payload = json!({ "previous_boot_id": before, "startup_transaction": started });
            record::event(sql, id, "resumed", payload)?;
            sql.query("DELETE FROM settings WHERE key='update_admission'", &[])?;
            Ok(())
        })
        .await?;
        self.fleet.end_stop(&id);
        self.chat.changed();
        self.log(&id, "resumed", &fields);
        Ok(())
    }

    /// What the desktop shows of a stop.
    async fn view(&self, held: &Held, id: &str) -> Result<Value> {
        let stop = self.find(id).await?;
        let snapshot = self.fleet.snapshot(None).await?;
        let of = id.to_owned();
        let read = self.store.read(move |sql| {
            let query = "SELECT session_id,required,confirmed_at,invalidated_at FROM \
                         hub_stop_targets WHERE stop_id=$1";
            let targets = sql.query(query, &[of.as_str().into()])?;
            let waits = targets.iter().filter(|target| {
                let answered = record::left(target, "confirmed_at", "invalidated_at");
                flag(target, "required") && !answered
            });
            let waits: Vec<String> = waits.map(|target| text(target, "session_id")).collect();
            let receipts = sql.query(
                "SELECT member_id,generation,attempt,outcome,observed_at FROM \
                 hub_stop_member_receipts WHERE stop_id=$1 ORDER BY \
                 attempt,observed_at,member_id",
                &[of.as_str().into()],
            )?;
            let receipts = receipts.iter().map(|receipt| {
                json!({
                    "member_id": receipt.text("member_id"),
                    "generation": receipt.text("generation"),
                    "attempt": receipt.number("attempt"),
                    "outcome": receipt.text("outcome"),
                    "observed_at": receipt.text("observed_at"),
                })
            });
            let receipts: Vec<Value> = receipts.collect();
            Ok((waits, record::in_turn(sql, &of)?, receipts))
        });
        let (coordinators, in_turn, receipts) = read.await?;
        let told = |name: &str| stop.text(name);
        let error = told("last_error_code").map(|code| {
            let actions: &[&str] = match code {
                _ if stop.is_over() || stop.is(&["applied"]) => &[],
                "commit_persistence_pending" => &["commit"],
                _ => &["retry", "cancel"],
            };
            json!({ "code": code, "detail": told("last_error_detail"), "actions": actions })
        });
        let force = stop.at("force_at").filter(|_| !stop.is_update());
        Ok(json!({
            "stop_id": stop.id(),
            "source_id": told("source_id"),
            "reason": stop.reason(),
            "state": stop.state(),
            "target_version": told("target_version"),
            "transaction_id": told("apply_transaction_id"),
            "requested_at": told("requested_at"),
            "deadline_at": told("deadline_at"),
            "force_at": told("force_at"),
            "grace_started_at": told("grace_started_at"),
            "backup_id": told("backup_id"),
            "backup_pending": held.copies.contains_key(id),
            "retry_not_before": told("retry_not_before"),
            "ready": stop.is(&["ready"]),
            "forced": force.is_some_and(|force| self.now() >= force),
            "waiting_for": {
                "coordinators": coordinators,
                "leaders_in_turn": in_turn,
                "members": unproven(&snapshot),
            },
            "receipts": receipts,
            "error": error,
            "drain": {
                "owner": stop.owner(),
                "boot_id": told("drain_boot_id"),
                "generation": stop.generation(),
                "lease": told("drain_lease"),
            },
        }))
    }

    async fn close(&self) {
        let mut held = self.held.lock().await;
        held.ended = true;
        if let Some(timer) = held.timer.take() {
            timer.abort();
        }
        for (_, copy) in held.copies.drain() {
            copy.cancel.cancel();
        }
    }
}

fn unproven(snapshot: &Snapshot) -> Vec<Value> {
    let members = snapshot.members.iter();
    let members = members.filter(|member| member.live || !member.proof_complete);
    let told = members.map(|member| {
        json!({
            "member_id": member.member_id,
            "state": member.state,
            "proof_complete": member.proof_complete,
        })
    });
    told.collect()
}

/// Nobody has to read about a stop that ended.
fn withdraw(sql: &Transaction<'_>, stop: &str, state: &str) -> Result<()> {
    let query = "UPDATE chat_status_notices SET cancelled_at=COALESCE(cancelled_at,now()),error=$2 \
                 WHERE turn_id LIKE $1 AND handled_at IS NULL";
    let (of, why) = (format!("%:{stop}:%"), format!("Parada {state}"));
    sql.query(query, &[of.into(), why.into()])?;
    Ok(())
}

/// The plans for which `session` had not confirmed yet.
fn confirm(
    sql: &Transaction<'_>,
    stop: &str,
    session: &str,
    snapshot: &Snapshot,
) -> Result<Vec<String>> {
    let found = record::find(sql, stop)?;
    let takes = found.is_some_and(|stop| !stop.is_over());
    conflict(takes, "La parada no admite confirmaciones.")?;
    let targets = sql.query(
        "SELECT target.*,p.state AS plan_state,p.created_by,c.leader_id,c.leader_changed_at,\
         c.closed_at AS channel_closed,actor.closed_at AS actor_closed,actor.removed_at AS \
         actor_removed FROM hub_stop_targets target JOIN chat_team_plans p ON \
         p.id=target.plan_id JOIN chat_channels c ON c.id=p.master_channel_id JOIN chat_sessions \
         actor ON actor.id=target.session_id WHERE target.stop_id=$1 AND target.session_id=$2 \
         AND target.target_kind='coordinator' AND target.required=1 AND target.invalidated_at IS \
         NULL ORDER BY target.plan_id,target.id",
        &[stop.into(), session.into()],
    )?;
    let message = "Esta sesión no es un coordinador requerido para la parada.";
    check(!targets.is_empty(), message, 403)?;
    let mut plans = Vec::new();
    for target in &targets {
        let gone = record::left(target, "actor_closed", "actor_removed");
        let message = "La sesión coordinadora está cerrada o removida y no puede confirmar.";
        check(!gone, message, 403)?;
        let state = target.text("plan_state").unwrap_or_default();
        let ended = ["paused", "cancelled", "completed", "prepared"].contains(&state);
        let own = |name: &str| target.text(name) == Some(session);
        let leads = own("created_by") && own("leader_id");
        let is_open = target.text("channel_closed").is_none();
        let message = "La autoridad del coordinador cambió; la confirmación no se reutiliza.";
        check(!ended && is_open && leads, message, 403)?;
        let same = target.text("authority_generation") == Some(&record::authority(target));
        let message = "La autoridad del coordinador cambió; volvé a consultar el estado.";
        conflict(same, message)?;
        if target.text("confirmed_at").is_some() {
            continue;
        }
        let (id, plan) = (text(target, "id"), text(target, "plan_id"));
        sql.query(
            "UPDATE hub_stop_targets SET confirmed_at=now(),confirmed_members=$2 WHERE id=$1 AND \
             confirmed_at IS NULL",
            &[
                id.as_str().into(),
                Param::Json(record::fingerprint(snapshot, &plan)),
            ],
        )?;
        let payload = json!({ "target_id": id, "plan_id": plan });
        record::event_of(sql, stop, "confirmed", Some(session), payload)?;
        plans.push(plan);
    }
    Ok(plans)
}

impl StopConfirmation for Stops {
    fn confirm<'a>(
        &'a self,
        agent: &'a AgentContext,
        session_key: &'a str,
        stop: &'a str,
    ) -> Reply<'a, JsValue> {
        Box::pin(async move {
            let view = self.confirmed(agent, session_key, stop).await;
            Ok(js(view.map_err(ContractError::from)?))
        })
    }
}
