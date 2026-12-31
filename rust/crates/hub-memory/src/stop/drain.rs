//! The gate of an update. It lets no new call of the tools in, and gives a lease once nothing that
//! a stop would cut is in course.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::task::AbortHandle;

use crate::cancel::{Cancel, CancelHandle};
use crate::context::{Clock, Signals};
use crate::data::new_id;
use crate::error::Result;
use crate::service::backups::Backups;

/// One that nobody cancels nor uses ends on its own.
const LEASE_MS: i64 = 10 * 60_000;
/// What has to be left of it for the desktop to do its part.
const LEFT_MS: i64 = 60_000;
const REOPEN: Duration = Duration::from_secs(5);

/// Why there is no lease yet.
#[derive(Clone, Debug, PartialEq)]
pub struct Reason {
    pub code: &'static str,
    pub count: Option<usize>,
}

impl Reason {
    fn new(code: &'static str) -> Self {
        Self { code, count: None }
    }

    fn many(code: &'static str, count: usize) -> Self {
        Self {
            code,
            count: Some(count),
        }
    }

    /// It ends without anybody doing anything.
    pub fn converges(&self) -> bool {
        ["jobs_nonresumable", "mcp_inflight"].contains(&self.code)
    }

    pub fn json(&self) -> Value {
        match self.count {
            Some(count) => json!({ "code": self.code, "count": count }),
            None => json!({ "code": self.code }),
        }
    }
}

/// Only the process that gave it takes it back.
#[derive(Clone, Debug, PartialEq)]
pub struct Lease {
    pub id: String,
    pub generation: u64,
    pub boot: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Acquired {
    Granted { lease: Lease, expires_in: i64 },
    Refused(Vec<Reason>),
}

impl Acquired {
    fn refused(code: &'static str) -> Self {
        Self::Refused(vec![Reason::new(code)])
    }

    pub fn json(&self) -> Value {
        match self {
            Self::Granted { lease, expires_in } => json!({
                "ok": true,
                "lease": lease.id,
                "generation": lease.generation,
                "expires_in_ms": expires_in,
                "boot_id": lease.boot,
            }),
            Self::Refused(reasons) => {
                let reasons: Vec<Value> = reasons.iter().map(Reason::json).collect();
                json!({ "ok": false, "reasons": reasons })
            }
        }
    }
}

/// The first start of a new version, that attends only when the desktop says so.
struct Startup {
    id: String,
    transaction: String,
    token: Option<String>,
}

#[derive(Default)]
struct State {
    inflight: usize,
    draining: bool,
    acquiring: bool,
    lease: Option<String>,
    generation: u64,
    /// With what the admission was closed, for an attempt or for the lease.
    token: Option<String>,
    expires_at: i64,
    expiry: Option<AbortHandle>,
    committed: bool,
    /// An attempt that found work in course keeps everything closed for it to end.
    pending: bool,
    version: u64,
    /// The person is leaving.
    shutdown: bool,
    shutdown_token: Option<String>,
    startup: Option<Startup>,
    startup_expiry: Option<AbortHandle>,
    admitted: Option<String>,
    leaving: bool,
}

impl State {
    fn owns(&self, lease: &Lease, boot: &str) -> bool {
        self.lease.as_ref() == Some(&lease.id)
            && self.generation == lease.generation
            && lease.boot == boot
    }

    fn unwatch(&mut self) {
        if let Some(expiry) = self.expiry.take() {
            expiry.abort();
        }
    }

    /// Without attempt nor lease. Gives what closes the admission.
    fn let_go(&mut self) -> Option<String> {
        self.unwatch();
        self.pending = false;
        self.version += 1;
        self.lease = None;
        self.expires_at = 0;
        self.leaving = false;
        self.draining = self.shutdown;
        self.token.take()
    }
}

pub struct Drain {
    boot: String,
    clock: Arc<dyn Clock>,
    signals: Arc<dyn Signals>,
    state: Mutex<State>,
    /// The memory, once it opens.
    memory: Mutex<Option<Arc<Backups>>>,
    leave: CancelHandle,
    left: Cancel,
}

/// A call of the tools in course, until it is dropped.
pub struct InFlight(Arc<Drain>);

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.inflight = state.inflight.saturating_sub(1);
    }
}

impl Drain {
    pub fn new(clock: Arc<dyn Clock>, signals: Arc<dyn Signals>) -> Self {
        let (leave, left) = Cancel::pair();
        Self {
            boot: new_id(),
            clock,
            signals,
            state: Mutex::default(),
            memory: Mutex::default(),
            leave,
            left,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn memory(&self) -> Option<Arc<Backups>> {
        let memory = self.memory.lock();
        memory.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The one of this process.
    pub fn boot(&self) -> &str {
        &self.boot
    }

    /// Resolves once a committed update asks this process to leave.
    pub fn left(&self) -> &Cancel {
        &self.left
    }

    /// `None` while the tools are closed.
    pub fn admit(self: &Arc<Self>) -> Option<InFlight> {
        let mut state = self.state();
        if state.draining {
            return None;
        }
        state.inflight += 1;
        Some(InFlight(self.clone()))
    }

    /// `work` apart, so that whoever ends the wait does not cut it.
    fn after<F>(
        self: &Arc<Self>,
        wait: Duration,
        work: impl FnOnce(Arc<Self>) -> F + Send + 'static,
    ) -> AbortHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let own = Arc::downgrade(self);
        let waiting = tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            if let Some(own) = own.upgrade() {
                tokio::spawn(work(own));
            }
        });
        waiting.abort_handle()
    }

    fn expire(self: &Arc<Self>, state: &mut State, left: i64) {
        state.unwatch();
        let wait = Duration::from_millis(left.unsigned_abs());
        let expiry = self.after(wait, |own| async move {
            own.release("vencimiento").await;
        });
        state.expiry = Some(expiry);
    }

    /// Whether what `token` closed is open again.
    async fn reopen(&self, token: Option<String>, why: &str) -> bool {
        let Some(token) = token else {
            return true;
        };
        let reopened = match self.memory() {
            Some(memory) => matches!(memory.admission().reopen(&token).await, Ok(true)),
            None => false,
        };
        if !reopened {
            self.signals.log(&format!(
                "[update-drain] la reapertura de admisiones no se confirmó ({why})"
            ));
        }
        reopened
    }

    /// Ends the attempt or the lease in course.
    async fn release(&self, why: &str) -> bool {
        let token = {
            let mut state = self.state();
            if state.committed {
                return true;
            }
            state.let_go()
        };
        self.reopen(token, why).await
    }

    /// The memory opens. What was closed before it was there is closed also in it.
    pub async fn attach(&self, memory: &Arc<Backups>) {
        {
            let mut held = self.memory.lock().unwrap_or_else(PoisonError::into_inner);
            *held = Some(memory.clone());
        }
        let is_closed = |state: &State| state.startup.is_some() || state.shutdown;
        if !is_closed(&self.state()) {
            return;
        }
        let token = match memory.admission().close().await {
            Ok(token) => token,
            Err(error) => {
                let line = "[update-drain] no se pudo cerrar la compuerta al arrancar";
                self.signals.log(&format!("{line}: {error}"));
                return;
            }
        };
        let unused = {
            let state = &mut *self.state();
            match &mut state.startup {
                Some(startup) => startup.token.replace(token),
                None if state.shutdown => state.shutdown_token.replace(token),
                None => Some(token),
            }
        };
        self.reopen(unused, "arranque").await;
    }

    /// Before anybody can enter: this start belongs to an update, and stays closed until
    /// [`Drain::admit_startup`].
    pub fn begin_startup(self: &Arc<Self>, transaction: &str) {
        let mut state = self.state();
        let id = new_id();
        state.draining = true;
        state.admitted = None;
        state.startup = Some(Startup {
            id: id.clone(),
            transaction: transaction.to_owned(),
            token: None,
        });
        let wait = Duration::from_millis(LEASE_MS.unsigned_abs());
        let expiry = self.after(wait, |own| own.expire_startup(id));
        state.startup_expiry = Some(expiry);
    }

    async fn reopen_startup(&self, token: Option<String>, why: &str) -> bool {
        let Some(memory) = self.memory() else {
            return false;
        };
        let reopening = async {
            match memory.admission().is_closed() {
                true => self.reopen(token, why).await,
                // It may be that only the job queue does not know.
                false => memory.admission().confirm_open().await,
            }
        };
        let reopened = tokio::time::timeout(REOPEN, reopening).await;
        reopened.unwrap_or(false)
    }

    /// Whether the start `id` still waited.
    fn finish_startup(&self, id: &str) -> bool {
        let mut state = self.state();
        let Some(startup) = state.startup.take_if(|startup| startup.id == id) else {
            return false;
        };
        if let Some(expiry) = state.startup_expiry.take() {
            expiry.abort();
        }
        state.admitted = Some(startup.transaction);
        state.draining = state.shutdown;
        true
    }

    /// The desktop never came: the tools open anyway, and the rest as soon as it can.
    async fn expire_startup(self: Arc<Self>, id: String) {
        loop {
            let (transaction, token) = {
                let mut state = self.state();
                let waits = state.startup.as_ref().filter(|startup| startup.id == id);
                let Some(startup) = waits else {
                    return;
                };
                let known = (startup.transaction.clone(), startup.token.clone());
                state.draining = state.shutdown;
                known
            };
            let why = "vencimiento del arranque cerrado";
            if self.reopen_startup(token, why).await {
                self.finish_startup(&id);
                return;
            }
            self.signals.log(&format!(
                "[update-drain] el arranque {transaction} venció sin confirmar la reapertura; se \
                 reintenta"
            ));
            tokio::time::sleep(REOPEN).await;
        }
    }

    /// Opens everything for the update that started this process. The error is the reason.
    pub async fn admit_startup(&self, transaction: &str, boot: &str) -> Result<(), &'static str> {
        let (id, token) = {
            let state = self.state();
            let startup = state.startup.as_ref().ok_or("not_starting")?;
            if startup.transaction != transaction {
                return Err("transaction_mismatch");
            }
            if boot != self.boot {
                return Err("boot_mismatch");
            }
            (startup.id.clone(), startup.token.clone())
        };
        if !self.reopen_startup(token, "admisión del arranque").await {
            return Err("reopen_not_confirmed");
        }
        self.finish_startup(&id).then_some(()).ok_or("not_starting")
    }

    /// Whether `transaction` already opened this process.
    pub fn is_admitted(&self, transaction: &str) -> bool {
        self.state().admitted.as_deref() == Some(transaction)
    }

    /// Takes over an admission that is already closed, without opening it in between.
    pub fn adopt(self: &Arc<Self>, token: &str) -> bool {
        let mut state = self.state();
        let taken = state.startup.is_some()
            || state.lease.is_some()
            || state.acquiring
            || state.pending
            || state.committed;
        if taken {
            return false;
        }
        self.wait_for(&mut state, token.to_owned());
        true
    }

    fn wait_for(self: &Arc<Self>, state: &mut State, token: String) -> u64 {
        state.pending = true;
        state.version += 1;
        state.token = Some(token);
        state.expires_at = self.clock.now_ms() + LEASE_MS;
        self.expire(state, LEASE_MS);
        state.version
    }

    /// Answers at once: with a lease, or with what keeps it from giving one. What only has to end
    /// leaves everything closed for the next time.
    pub async fn acquire(self: &Arc<Self>) -> Acquired {
        let held = {
            let mut state = self.state();
            if state.startup.is_some() || state.lease.is_some() || state.acquiring {
                return Acquired::refused("already_draining");
            }
            state.acquiring = true;
            state.draining = true;
            state.pending.then_some(state.version)
        };
        let answer = self.attempt(held).await;
        self.state().acquiring = false;
        answer
    }

    async fn close(self: &Arc<Self>, memory: &Backups) -> Result<u64, Acquired> {
        let closed = memory.admission().close().await;
        let mut state = self.state();
        let token = match closed {
            Ok(token) => token,
            Err(error) => {
                state.draining = state.shutdown;
                let code = match error.code().as_deref() {
                    Some("already_draining") => "already_draining",
                    _ => "blockers_unknown",
                };
                return Err(Acquired::refused(code));
            }
        };
        // The person asked to leave meanwhile.
        if state.shutdown && state.shutdown_token.is_none() {
            state.shutdown_token = Some(token);
            return Err(Acquired::refused("already_draining"));
        }
        Ok(self.wait_for(&mut state, token))
    }

    async fn attempt(self: &Arc<Self>, held: Option<u64>) -> Acquired {
        let Some(memory) = self.memory() else {
            let mut state = self.state();
            state.draining = state.shutdown;
            return Acquired::refused("blockers_unknown");
        };
        let version = match held {
            Some(version) => version,
            None => match self.close(&memory).await {
                Ok(version) => version,
                Err(refused) => return refused,
            },
        };
        let mut reasons = Vec::new();
        match memory.busy(None).await {
            Ok(busy) => {
                if busy.fleet > 0 {
                    reasons.push(Reason::many("fleet_live", busy.fleet));
                }
                if busy.work > 0 {
                    reasons.push(Reason::many("jobs_nonresumable", busy.work));
                }
            }
            Err(_) => reasons.push(Reason::new("blockers_unknown")),
        }
        let (answer, let_go) = {
            let mut state = self.state();
            if !state.pending || state.version != version {
                return Acquired::refused("already_draining");
            }
            self.decide(&mut state, reasons)
        };
        if let Some((token, why)) = let_go {
            self.reopen(token, why).await;
        }
        answer
    }

    /// The answer of an attempt, and what it opens again.
    fn decide(
        self: &Arc<Self>,
        state: &mut State,
        mut reasons: Vec<Reason>,
    ) -> (Acquired, Option<(Option<String>, &'static str)>) {
        let has = |reasons: &[Reason], code| reasons.iter().any(|reason| reason.code == code);
        if has(&reasons, "fleet_live") {
            let token = state.let_go();
            return (Acquired::Refused(reasons), Some((token, "flota viva")));
        }
        if has(&reasons, "jobs_nonresumable") {
            state.draining = false;
            return (Acquired::Refused(reasons), None);
        }
        // Read last: with the door closed it can only have gone down.
        if state.inflight > 0 {
            reasons.push(Reason::many("mcp_inflight", state.inflight));
        }
        if !reasons.is_empty() {
            if reasons.iter().all(Reason::converges) {
                state.draining = true;
                return (Acquired::Refused(reasons), None);
            }
            let why = "bloqueos no convergentes";
            return (Acquired::Refused(reasons), Some((state.let_go(), why)));
        }
        let left = state.expires_at - self.clock.now_ms();
        if left <= LEFT_MS {
            let why = "vencimiento antes del lease";
            let answer = Acquired::refused("already_draining");
            return (answer, Some((state.let_go(), why)));
        }
        let id = new_id();
        state.pending = false;
        state.shutdown = false;
        state.committed = false;
        state.leaving = false;
        state.lease = Some(id.clone());
        state.generation += 1;
        self.expire(state, left);
        let lease = Lease {
            id,
            generation: state.generation,
            boot: self.boot.clone(),
        };
        let expires_in = left;
        (Acquired::Granted { lease, expires_in }, None)
    }

    /// An attempt found work in course and still waits.
    pub fn is_pending(&self) -> bool {
        let state = self.state();
        state.pending && state.lease.is_none() && !state.committed
    }

    /// `None` without an attempt that waits; else, whether everything is open again.
    pub async fn cancel_pending(&self) -> Option<bool> {
        if !self.is_pending() {
            return None;
        }
        Some(self.release("cancelación pendiente").await)
    }

    /// The milliseconds that `lease` has left.
    pub fn confirm(&self, lease: &Lease) -> Option<i64> {
        let state = self.state();
        let left = state.expires_at - self.clock.now_ms();
        let holds = !state.committed && state.owns(lease, &self.boot) && left > 0;
        holds.then_some(left)
    }

    /// From here on there is no way back: nothing enters again and the process leaves.
    pub fn commit(&self, lease: &Lease) -> bool {
        if self.confirm(lease).is_none() {
            return false;
        }
        let mut state = self.state();
        state.committed = true;
        state.unwatch();
        true
    }

    pub fn is_committed(&self, lease: &Lease) -> bool {
        let state = self.state();
        state.committed && state.owns(lease, &self.boot)
    }

    /// Asks the process to leave, once the commit is written where it stays.
    pub fn go(&self) -> bool {
        let mut state = self.state();
        if state.committed && !state.leaving {
            state.leaving = true;
            self.leave.cancel();
        }
        state.committed
    }

    /// `None` when `lease` is not the one in course; else, whether everything is open again.
    pub async fn cancel(&self, lease: &str, generation: u64) -> Option<bool> {
        {
            let state = self.state();
            let same = state.lease.as_deref() == Some(lease) && state.generation == generation;
            if state.committed || !same {
                return None;
            }
        }
        Some(self.release("cancelación").await)
    }

    /// The person leaves: nothing new begins and what is in course ends.
    pub async fn begin_shutdown(&self) {
        let closes = {
            let mut state = self.state();
            if state.shutdown || state.lease.is_some() || state.startup.is_some() {
                return;
            }
            state.shutdown = true;
            state.draining = true;
            if state.pending {
                state.unwatch();
                state.shutdown_token = state.token.take();
                state.pending = false;
                state.version += 1;
                state.expires_at = 0;
            }
            state.shutdown_token.is_none() && !state.acquiring
        };
        let Some(memory) = self.memory().filter(|_| closes) else {
            return;
        };
        if let Ok(token) = memory.admission().close().await {
            let unused = {
                let mut state = self.state();
                match state.shutdown {
                    true => state.shutdown_token.replace(token),
                    false => Some(token),
                }
            };
            self.reopen(unused, "cancelación del cierre").await;
        }
    }

    pub async fn end_shutdown(&self) {
        let token = {
            let mut state = self.state();
            if !state.shutdown {
                return;
            }
            state.shutdown = false;
            state.shutdown_token.take()
        };
        self.reopen(token, "cancelación del cierre").await;
        let mut state = self.state();
        let taken = state.lease.is_some()
            || state.acquiring
            || state.pending
            || state.startup.is_some()
            || state.shutdown;
        if !taken {
            state.draining = false;
        }
    }

    pub async fn status(&self) -> Value {
        let counts = {
            let state = self.state();
            state.shutdown || state.pending
        };
        let (mut fleet, mut work, mut known) = (0, 0, true);
        if counts {
            let busy = match self.memory() {
                Some(memory) => memory.busy(None).await.ok(),
                None => None,
            };
            match busy {
                Some(busy) => (fleet, work) = (busy.fleet, busy.work),
                None => known = false,
            }
        }
        let state = self.state();
        let startup = state.startup.as_ref();
        json!({
            "inflight": state.inflight,
            "draining": state.draining,
            "boot_id": self.boot,
            "startup_transaction": startup.map(|startup| startup.transaction.clone()),
            "admitted_transaction": state.admitted,
            "fleet_live": fleet,
            "jobs_nonresumable": work,
            "blockers_known": known,
        })
    }
}
