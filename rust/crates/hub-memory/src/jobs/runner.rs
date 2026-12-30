//! Runs one job: its lease, its progress and what becomes of it at the end.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, iso_string};
use hub_store::{Param, Row};
use tokio::time::{MissedTickBehavior, interval_at, sleep};

use super::claim::{self, closed_until, recover};
use super::retention::{retain, until_next};
use crate::cancel::{Cancel, CancelHandle};
use crate::context::Context;
use crate::data::{js, new_id, object};
use crate::error::Result;
use crate::module::{Job, JobEnd, JobFailure, JobRun, Reply};
use crate::registry::Registry;
use crate::sql::{read, write};

const RENEWAL: Duration = Duration::from_secs(30);
const INTERRUPTED: &str = "Trabajo interrumpido; se puede reanudar";
const FAILED: &str =
    "No se pudo completar el trabajo; revisá disponibilidad y configuración de la fuente";
/// Refusals that another attempt would only repeat.
const FINAL: [u16; 3] = [404, 409, 422];
const CHANGES_BATCH: usize = 256;

pub struct Runner {
    context: Context,
    registry: Arc<Registry>,
    /// Owner of the leases of this process.
    worker: String,
    running: Mutex<HashMap<String, Arc<Run>>>,
    retention_at: AtomicI64,
    compaction_at: AtomicI64,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Runner {
    pub fn new(context: Context, registry: Arc<Registry>) -> Self {
        let now = context.clock.now_ms();
        Self {
            context,
            registry,
            worker: new_id(),
            running: Mutex::default(),
            retention_at: AtomicI64::new(now + 120_000),
            compaction_at: AtomicI64::new(now + 180_000),
        }
    }

    pub(super) fn context(&self) -> &Context {
        &self.context
    }

    fn memory_on(&self) -> bool {
        self.context.switches.enabled(ModuleId::Memory)
    }

    /// Cuts the jobs of the modules that were turned off.
    pub fn refresh_modules(&self) {
        for run in locked(&self.running).values() {
            run.check_modules();
        }
    }

    /// Recovers the jobs of dead processes and lets every module queue what is due. Returns the
    /// next instant in which there will be something to do.
    pub async fn schedule(&self) -> Result<Option<i64>> {
        let (db, now) = (&self.context.db, self.context.clock.now_ms());
        // With the queue closed nothing changes, not even the jobs of a dead process.
        if let Some(until) = read(db, move |sql| closed_until(sql, now)).await? {
            return Ok(Some(until));
        }
        let worker = self.worker.clone();
        let orphans = write(db, move |sql| recover(sql, &worker)).await?;
        for orphan in &orphans {
            let state = if orphan.failed { "fallido" } else { "en cola" };
            self.log(
                &orphan.job,
                &format!("el worker anterior se cerró con el trabajo en curso; queda {state}"),
            );
        }
        if !orphans.is_empty() {
            let signals = &self.context.signals;
            signals.wake_jobs();
            signals.sharing_dirty();
            signals.changed("memory");
        }
        if !self.memory_on() {
            return Ok(None);
        }
        let next = self.registry.schedule().await?;
        let retention = self.upkeep(&self.retention_at, retain).await?;
        let compact = |sql: &hub_store::Transaction<'_>| {
            let read = sql.compact_changes()?;
            Ok(until_next(read, CHANGES_BATCH))
        };
        let compaction = self.upkeep(&self.compaction_at, compact).await?;
        let own = retention.min(compaction);
        Ok(Some(next.map_or(own, |next| next.min(own))))
    }

    /// Runs `work` when it is due; it answers how long until the next time.
    async fn upkeep(
        &self,
        due: &AtomicI64,
        work: impl FnOnce(&hub_store::Transaction<'_>) -> Result<i64> + Send + 'static,
    ) -> Result<i64> {
        let clock = &self.context.clock;
        if clock.now_ms() >= due.load(Ordering::Relaxed) {
            let wait = write(&self.context.db, work).await?;
            due.store(clock.now_ms() + wait, Ordering::Relaxed);
        }
        Ok(due.load(Ordering::Relaxed))
    }

    pub async fn claim(&self) -> Result<Option<Job>> {
        if !self.memory_on() {
            return Ok(None);
        }
        let (blocked, worker) = (self.registry.blocked_jobs(), self.worker.clone());
        let cut = iso_string(self.context.clock.now_ms()).unwrap_or_default();
        write(&self.context.db, move |sql| {
            claim::claim(sql, &worker, &blocked, &cut)
        })
        .await
    }

    /// The next instant with a job to claim, and the one in which the lease of another process
    /// expires.
    pub async fn next(&self) -> Result<(Option<i64>, Option<i64>)> {
        if !self.memory_on() {
            return Ok((None, None));
        }
        let (blocked, worker) = (self.registry.blocked_jobs(), self.worker.clone());
        let now = self.context.clock.now_ms();
        read(&self.context.db, move |sql| {
            let cut = iso_string(now).unwrap_or_default();
            let job = claim::next_job_at(sql, &blocked, &cut, now)?;
            Ok((job, claim::next_lease_at(sql, &worker, now)?))
        })
        .await
    }

    /// Puts back a job claimed while the service was closing.
    pub async fn requeue(&self, job: &Job) -> Result<()> {
        self.run_of(job, &Cancel::never()).put_back().await
    }

    fn run_of(&self, job: &Job, closing: &Cancel) -> Arc<Run> {
        let (handle, cancel) = Cancel::pair();
        Arc::new(Run {
            context: self.context.clone(),
            registry: self.registry.clone(),
            worker: self.worker.clone(),
            job: job.clone(),
            closing: closing.clone(),
            stopped: Mutex::default(),
            handle,
            cancel,
        })
    }

    /// Claims a job and runs it; `false` when there was none.
    pub async fn once(&self, stop: &Cancel) -> Result<bool> {
        let Some(job) = self.claim().await? else {
            return Ok(false);
        };
        self.run(&job, stop).await?;
        Ok(true)
    }

    /// Runs a claimed job to its end. An error is one of the database, and then the job goes back
    /// to the queue when its lease expires.
    pub async fn run(&self, job: &Job, stop: &Cancel) -> Result<()> {
        let run = self.run_of(job, stop);
        let _listed = Listed::new(self, &run);
        let interrupt = async {
            stop.cancelled().await;
            run.stop(Stop::Interrupted);
            std::future::pending::<()>().await;
        };
        tokio::select! {
            done = self.work(&run) => done,
            () = run.keep_lease() => Ok(()),
            () = interrupt => Ok(()),
        }
    }

    async fn work(&self, run: &Arc<Run>) -> Result<()> {
        match self.attempt(run).await {
            Ok(()) => Ok(()),
            Err(_) if run.stopped_by(Stop::ModuleOff) => run.put_back().await,
            Err(failure) => {
                self.fail(run, failure).await;
                Ok(())
            }
        }
    }

    async fn attempt(&self, run: &Arc<Run>) -> Result<(), JobFailure> {
        let now = || iso_string(self.context.clock.now_ms()).map_or(JsValue::Null, js);
        run.progress(object([
            ("started_at", now()),
            ("finished_at", JsValue::Null),
            ("stage", js("preparing")),
        ]))
        .await?;
        let module = self.registry.job_module(&run.job.kind).cloned();
        let module =
            module.ok_or_else(|| ContractError::new(422, "Tipo de trabajo desconocido"))?;
        let own = run.clone();
        // In a task of its own: what blocks or breaks in the module reaches neither the lease nor
        // the end of the job.
        let task = tokio::spawn(async move { module.run_job(&own.job, &*own).await });
        let end = task.await.unwrap_or_else(|broken| {
            Err(JobFailure {
                diagnostic: Some(broken.to_string()),
                ..JobFailure::default()
            })
        })?;
        if let JobEnd::Later(wait) = end {
            run.write(
                "UPDATE jobs SET state='waiting',lease_until=NULL,lease_owner=NULL,\
                 attempts=max(0,attempts-1),available_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||\
                 $3||' seconds'),updated_at=now() WHERE id=$1 AND lease_owner=$2",
                vec![wait.as_secs_f64().into()],
            )
            .await?;
            return Ok(());
        }
        run.progress(object([("finished_at", now())])).await?;
        run.write(
            "UPDATE jobs SET state='completed',lease_until=NULL,lease_owner=NULL,error=NULL,\
             updated_at=now() WHERE id=$1 AND lease_owner=$2",
            Vec::new(),
        )
        .await?;
        Ok(())
    }

    async fn fail(&self, run: &Run, failure: JobFailure) {
        let job = &run.job;
        let JobFailure {
            error,
            retry_after,
            diagnostic,
        } = failure;
        let interrupted = run.is_stopped();
        let message = match &error {
            Some(error) => error.message.as_str(),
            None if interrupted => INTERRUPTED,
            None => FAILED,
        };
        self.log(job, diagnostic.as_deref().unwrap_or(message));

        let refused = error.as_ref().is_some_and(|e| FINAL.contains(&e.status));
        let retry = (interrupted || !refused) && job.attempts < job.max_attempts;
        let attempts = i32::try_from(job.attempts).unwrap_or(i32::MAX);
        let seconds = match retry_after {
            Some(wait) if !wait.is_zero() => wait.as_secs_f64(),
            // A provider with too many requests needs minutes.
            _ if error.as_ref().is_some_and(|error| error.transient) => {
                (60.0 * 2f64.powi((attempts - 1).max(0))).min(1_800.0)
            }
            _ => (2f64.powi(attempts) * 5.0).min(300.0),
        };
        let state = if retry { "waiting" } else { "failed" };
        // Without the database the job goes back to the queue when its lease expires.
        let _ = run
            .write(
                "UPDATE jobs SET state=$3,error=$4,lease_until=NULL,lease_owner=NULL,\
                 available_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','+'||$5||' seconds'),\
                 updated_at=now() WHERE id=$1 AND lease_owner=$2",
                vec![state.into(), message.into(), seconds.into()],
            )
            .await;
        let prefix = match job.kind.as_str() {
            "gmail" => "Gmail: ",
            "sync" if crate::data::truthy(job.payload.get("since")) => "Período histórico: ",
            "sync" => "",
            _ => return,
        };
        let connector = crate::sql::param(job.payload.get("connector_id"));
        let text = format!("{prefix}{message}");
        let query = "UPDATE connectors SET last_error=$2 WHERE id=$1";
        let _ = self
            .context
            .db
            .query(query, vec![connector, text.into()])
            .await;
    }

    fn log(&self, job: &Job, text: &str) {
        let Job { id, kind, .. } = job;
        let (attempt, last) = (job.attempts, job.max_attempts);
        for line in text.lines() {
            let line = format!("[job {id}] {kind} intento {attempt}/{last}: {line}");
            self.context.signals.log(&line);
        }
    }
}

/// A run stays in the list until its job ended, however it ended.
struct Listed<'a>(&'a Runner, String);

impl<'a> Listed<'a> {
    fn new(runner: &'a Runner, run: &Arc<Run>) -> Self {
        locked(&runner.running).insert(run.job.id.clone(), run.clone());
        Self(runner, run.job.id.clone())
    }
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        locked(&self.0.running).remove(&self.1);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    ModuleOff,
    /// The service closes, or the job is no longer of this process.
    Interrupted,
}

struct Run {
    context: Context,
    registry: Arc<Registry>,
    worker: String,
    job: Job,
    /// The service closes.
    closing: Cancel,
    /// The first reason stays.
    stopped: Mutex<Option<Stop>>,
    handle: CancelHandle,
    cancel: Cancel,
}

impl Run {
    fn stop(&self, reason: Stop) {
        locked(&self.stopped).get_or_insert(reason);
        self.handle.cancel();
    }

    fn stopped_by(&self, reason: Stop) -> bool {
        *locked(&self.stopped) == Some(reason)
    }

    fn is_stopped(&self) -> bool {
        // The closing is seen here without waiting for the turn of whoever listens to it.
        if self.closing.is_cancelled() {
            self.stop(Stop::Interrupted);
        }
        self.cancel.is_cancelled()
    }

    fn check_modules(&self) {
        if !self.registry.job_enabled(&self.job.kind) {
            self.stop(Stop::ModuleOff);
        }
    }

    /// `rest` are the parameters from `$3` on. The inference of a recording is expensive: its
    /// writes, which can be repeated, wait for whoever holds the database. Three waits of thirty
    /// seconds still fit in the lease.
    async fn write(&self, query: &'static str, rest: Vec<Param>) -> Result<Vec<Row>> {
        let mut params = vec![self.job.id.as_str().into(), self.worker.as_str().into()];
        params.extend(rest);
        let mut waits = [250, 500].into_iter();
        loop {
            let done = self.context.db.query(query, params.clone()).await;
            let repeats = self.job.kind == "recording" && !self.is_stopped();
            let wait = match &done {
                Err(error) if repeats && error.is_busy() => waits.next(),
                _ => None,
            };
            let Some(wait) = wait else {
                return Ok(done?);
            };
            if self
                .cancel
                .or(sleep(Duration::from_millis(wait)))
                .await
                .is_none()
            {
                return Ok(done?);
            }
        }
    }

    /// Renews the lease until the job is of another one.
    async fn keep_lease(&self) {
        let mut ticks = interval_at(tokio::time::Instant::now() + RENEWAL, RENEWAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        while !self.is_stopped() {
            ticks.tick().await;
            let renewed = self
                .write(
                    "UPDATE jobs SET lease_until=strftime('%Y-%m-%dT%H:%M:%fZ','now',\
                     '+3 minutes') WHERE id=$1 AND lease_owner=$2 AND state='running' RETURNING id",
                    Vec::new(),
                )
                .await;
            if !renewed.is_ok_and(|rows| !rows.is_empty()) {
                self.stop(Stop::Interrupted);
            }
        }
        std::future::pending().await
    }

    /// Back to the queue as if it had not been claimed.
    async fn put_back(&self) -> Result<()> {
        self.write(
            "UPDATE jobs SET state='queued',attempts=max(0,attempts-1),lease_until=NULL,\
             lease_owner=NULL,available_at=now(),updated_at=now() WHERE id=$1 AND lease_owner=$2",
            Vec::new(),
        )
        .await?;
        Ok(())
    }
}

impl JobRun for Run {
    fn progress(&self, value: JsValue) -> Reply<'_, (), JobFailure> {
        Box::pin(async move {
            self.check_modules();
            self.check()?;
            let rows = self
                .write(
                    "UPDATE jobs SET progress=jsonb_merge(progress,$3),updated_at=now() WHERE \
                     id=$1 AND lease_owner=$2 AND state='running' RETURNING id",
                    vec![Param::Json(value)],
                )
                .await?;
            if rows.is_empty() {
                self.stop(Stop::Interrupted);
            }
            self.check()
        })
    }

    fn cancel(&self) -> &Cancel {
        &self.cancel
    }

    fn check(&self) -> Result<(), JobFailure> {
        match self.is_stopped() {
            true => Err(JobFailure::default()),
            false => Ok(()),
        }
    }
}
