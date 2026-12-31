//! The client of the drain of the core for an update. It takes the lease, confirms
//! it before every step that cannot be taken back, asks the core to stop under it and waits for that
//! same process to leave.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use hub_contracts::Secret;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::hint::Answer;
use super::report::UpdateReason;
use crate::{BoxFuture, Log};

/// The desktop gives a lease up this long before the core releases it by itself.
pub const LEASE_SAFETY: Duration = Duration::from_secs(60);
/// The TTL of the lease in the core; an answer with more is not valid.
pub const LEASE_TTL_MAX: Duration = Duration::from_secs(10 * 60);
pub const DRAIN_SECRET_HEADER: &str = "x-agenthub-update-secret";
/// What the core has to leave by itself after the commit. It is short: the gateways retry only for
/// 45 s. The core is never stopped by force to complete an update.
pub const CORE_EXIT_WAIT: Duration = Duration::from_secs(10);
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrainLease {
    pub lease: String,
    pub generation: i64,
    pub boot_id: String,
    pub deadline: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainError {
    /// The core accepted the commit and did not leave in time: nothing is exchanged.
    CoreDidNotExit,
    LeaseLost,
}

impl fmt::Display for DrainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::CoreDidNotExit => "core no salió tras el commit; no se intercambia nada",
            Self::LeaseLost => "drain_lease_lost",
        })
    }
}

impl std::error::Error for DrainError {}

pub struct Request {
    pub method: &'static str,
    pub path: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<String>,
}

pub trait DrainPorts: Send + Sync {
    /// An authenticated request to the core of this computer.
    fn call(&self, request: Request) -> BoxFuture<'_, Result<Answer, String>>;
    /// The pid of the core, and whether it is running.
    fn core(&self) -> (Option<u32>, bool);
    /// Of a process, or `None` when it does not exist.
    fn start_time(&self, pid: u32) -> BoxFuture<'_, Option<String>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Ok,
    /// There is no such lease any more.
    Gone,
    Forbidden,
    Unreachable,
}

impl Call {
    fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Gone => "gone",
            Self::Forbidden => "forbidden",
            Self::Unreachable => "unreachable",
        }
    }
}

struct Posted {
    result: Call,
    remaining: Option<i64>,
    reopened: Option<bool>,
}

fn safe_integer(value: Option<&Value>) -> Option<i64> {
    let found = value?.as_f64()?;
    #[allow(clippy::cast_possible_truncation)]
    (found.fract() == 0.0 && found.abs() <= MAX_SAFE_INTEGER).then_some(found as i64)
}

fn filled<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body.get(key)?.as_str().filter(|text| !text.is_empty())
}

fn parsed(answer: &Answer) -> Value {
    serde_json::from_str(&answer.body).unwrap_or(Value::Null)
}

fn ok(answer: &Answer) -> bool {
    (200..300).contains(&answer.status)
}

fn unreachable_core() -> Vec<UpdateReason> {
    vec![UpdateReason {
        code: "core_unreachable".to_owned(),
        count: None,
    }]
}

/// The stable reasons of a refusal; `None` when the list cannot be read.
fn reasons(body: &Value) -> Option<Vec<UpdateReason>> {
    let entries = body.get("reasons")?.as_array()?;
    if entries.iter().any(Value::is_null) {
        return None;
    }
    let found: Vec<UpdateReason> = entries
        .iter()
        .filter_map(|entry| {
            let code = entry.get("code")?.as_str()?;
            let stable = (1..=40).contains(&code.len())
                && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
            stable.then(|| UpdateReason {
                code: code.to_owned(),
                count: safe_integer(entry.get("count")),
            })
        })
        .collect();
    (!found.is_empty()).then_some(found)
}

pub struct DrainClient {
    ports: Arc<dyn DrainPorts>,
    secret: Secret,
    log: Log,
    exit_wait: Duration,
}

impl DrainClient {
    pub fn new(ports: Arc<dyn DrainPorts>, secret: Secret, log: Log) -> Self {
        Self {
            ports,
            secret,
            log,
            exit_wait: CORE_EXIT_WAIT,
        }
    }

    async fn call(
        &self,
        method: &'static str,
        path: &'static str,
        body: Option<Value>,
    ) -> Result<Answer, String> {
        let mut headers = vec![(DRAIN_SECRET_HEADER, self.secret.expose().to_owned())];
        if body.is_some() {
            headers.push(("Content-Type", "application/json".to_owned()));
        }
        let request = Request {
            method,
            path,
            headers,
            body: body.map(|body| body.to_string()),
        };
        self.ports.call(request).await
    }

    /// The lease is still valid by the local clock; before every step `confirm` is also needed.
    pub fn held(&self, lease: &DrainLease) -> bool {
        Instant::now() < lease.deadline
    }

    /// The atomic gate of the core: stable reasons, or the core left draining under a lease.
    pub async fn acquire(&self) -> Result<DrainLease, Vec<UpdateReason>> {
        let requested = Instant::now();
        let Ok(answer) = self.call("POST", "/api/internal/update-drain", None).await else {
            return Err(unreachable_core());
        };
        let body = parsed(&answer);
        if !ok(&answer) {
            return Err(reasons(&body).unwrap_or_else(unreachable_core));
        }
        let lease = body.get("lease").and_then(Value::as_str);
        let generation = safe_integer(body.get("generation"));
        let expires = safe_integer(body.get("expires_in_ms"))
            .and_then(|expires| u64::try_from(expires).ok())
            .map(Duration::from_millis)
            .filter(|expires| *expires > LEASE_SAFETY && *expires <= LEASE_TTL_MAX);
        if let (Some(lease), Some(generation @ 0..), Some(boot_id), Some(expires)) =
            (lease, generation, filled(&body, "boot_id"), expires)
            && !lease.is_empty()
        {
            // The term counts from the request: the core granted the lease before answering.
            return Ok(DrainLease {
                lease: lease.to_owned(),
                generation,
                boot_id: boot_id.to_owned(),
                deadline: requested + expires - LEASE_SAFETY,
            });
        }
        (self.log)(
            "[updater] respuesta de drenaje inválida; se ignora y se cancela lo que haya concedido",
        );
        if let (Some(lease), Some(generation)) = (lease, generation) {
            self.cancel(lease, generation).await;
        }
        Err(unreachable_core())
    }

    /// Reopens an attempt with blockers when updates are turned off or the app leaves.
    pub async fn cancel_pending(&self) {
        let path = "/api/internal/update-drain/pending/cancel";
        match self.call("POST", path, None).await {
            Ok(answer) => {
                let reopened = parsed(&answer).get("reopened").and_then(Value::as_bool);
                if ok(&answer) && reopened == Some(false) {
                    (self.log)(
                        "[updater] core canceló el drenaje pendiente pero no confirmó la reapertura de admisiones; el worker las recupera al vencer el cierre",
                    );
                } else if !ok(&answer) && answer.status != 409 {
                    (self.log)(&format!(
                        "[updater] no se pudo cancelar el drenaje pendiente (HTTP {})",
                        answer.status
                    ));
                }
            }
            Err(error) => (self.log)(&format!(
                "[updater] no se pudo cancelar el drenaje pendiente: {error}"
            )),
        }
    }

    /// Whether the core started closed and still waits for that transaction.
    pub async fn waits_for(&self, transaction: &str) -> bool {
        let status = self
            .call("GET", "/api/internal/update-drain/status", None)
            .await;
        status.is_ok_and(|status| {
            ok(&status) && filled(&parsed(&status), "startup_transaction") == Some(transaction)
        })
    }

    /// Opens a core started by a transaction, only after seeing its boot id and getting its explicit
    /// acknowledgement.
    pub async fn admit_startup(&self, transaction: &str) -> bool {
        let failed = |error: String| {
            (self.log)(&format!(
                "[updater] no se pudo admitir el core nuevo: {error}"
            ));
            false
        };
        let status = match self
            .call("GET", "/api/internal/update-drain/status", None)
            .await
        {
            Ok(status) => status,
            Err(error) => return failed(error),
        };
        let current = parsed(&status);
        let Some(boot_id) = filled(&current, "boot_id") else {
            return false;
        };
        if !ok(&status) || !current.get("draining").is_some_and(Value::is_boolean) {
            return false;
        }
        // Even when it already counts as admitted the request is repeated: its idempotent branch
        // resumes what was applied, and only its acknowledgement counts.
        let is = |key: &str| current.get(key).and_then(Value::as_str) == Some(transaction);
        if !is("admitted_transaction") && !is("startup_transaction") {
            return false;
        }
        let body = json!({ "transaction_id": transaction, "boot_id": boot_id });
        match self
            .call("POST", "/api/internal/update-admit", Some(body))
            .await
        {
            Ok(answer) => {
                ok(&answer) && parsed(&answer).get("admitted") == Some(&Value::Bool(true))
            }
            Err(error) => failed(error),
        }
    }

    async fn post(&self, path: &'static str, body: Value) -> Posted {
        let posted = |result| Posted {
            result,
            remaining: None,
            reopened: None,
        };
        match self.call("POST", path, Some(body)).await {
            Ok(answer) if ok(&answer) => {
                let body = parsed(&answer);
                Posted {
                    result: Call::Ok,
                    remaining: safe_integer(body.get("remaining_ms")),
                    reopened: body.get("reopened").and_then(Value::as_bool),
                }
            }
            Ok(answer) => posted(match answer.status {
                409 => Call::Gone,
                403 => Call::Forbidden,
                _ => Call::Unreachable,
            }),
            Err(error) => {
                (self.log)(&format!("[updater] {path}: {error}"));
                posted(Call::Unreachable)
            }
        }
    }

    fn body_of(lease: &DrainLease) -> Value {
        json!({ "lease": lease.lease, "generation": lease.generation, "boot_id": lease.boot_id })
    }

    pub async fn cancel(&self, lease: &str, generation: i64) {
        let body = json!({ "lease": lease, "generation": generation });
        let posted = self.post("/api/internal/update-drain/cancel", body).await;
        if posted.result == Call::Ok && posted.reopened == Some(false) {
            (self.log)(
                "[updater] core canceló el drenaje pero no confirmó la reapertura de admisiones; el worker las recupera al vencer el cierre",
            );
        }
        // `Gone`: it expired or the core restarted; anything else could not be confirmed and the
        // core releases it by its TTL.
        if matches!(posted.result, Call::Forbidden | Call::Unreachable) {
            let result = posted.result.name();
            (self.log)(&format!(
                "[updater] no se pudo cancelar el drenaje ({result}); core lo libera solo al vencer"
            ));
        }
    }

    /// Confirms, right before an irreversible step, that this lease is in force in the same core.
    /// Any other answer, a failure of the network included, is a lost lease.
    pub async fn confirm(&self, lease: &mut DrainLease, step: &str) -> Result<(), DrainError> {
        let posted = self
            .post("/api/internal/update-drain/confirm", Self::body_of(lease))
            .await;
        let remaining = posted
            .remaining
            .and_then(|remaining| u64::try_from(remaining).ok())
            .map(Duration::from_millis)
            .filter(|remaining| *remaining > LEASE_SAFETY);
        match remaining {
            Some(remaining) if posted.result == Call::Ok => {
                lease.deadline = Instant::now() + remaining - LEASE_SAFETY;
                Ok(())
            }
            _ => {
                let result = posted.result.name();
                (self.log)(&format!(
                    "[updater] lease de drenaje perdido antes de {step} ({result})"
                ));
                Err(DrainError::LeaseLost)
            }
        }
    }

    /// The last step before what cannot be taken back: confirms the lease and asks the core to stop
    /// under it. It gives the identity that left.
    pub async fn commit(&self, lease: &mut DrainLease) -> Result<(u32, String), DrainError> {
        let (pid, running) = self.ports.core();
        let found = match pid {
            Some(pid) => self.ports.start_time(pid).await.map(|start| (pid, start)),
            None => None,
        };
        let Some((pid, start)) = found.filter(|_| running) else {
            (self.log)("[updater] core no está corriendo bajo el lease");
            return Err(DrainError::LeaseLost);
        };
        self.confirm(lease, "detener core").await?;
        let posted = self
            .post("/api/internal/update-drain/commit", Self::body_of(lease))
            .await;
        if posted.result != Call::Ok {
            let result = posted.result.name();
            (self.log)(&format!(
                "[updater] el commit del drenaje no se aceptó ({result})"
            ));
            return Err(DrainError::LeaseLost);
        }
        let exited = || async { self.ports.start_time(pid).await.as_ref() != Some(&start) };
        let step = Duration::from_millis(250);
        let mut waited = Duration::ZERO;
        while waited < self.exit_wait && !exited().await {
            tokio::time::sleep(step).await;
            waited += step;
        }
        if !exited().await {
            (self.log)(
                "[updater] core no salió solo tras el commit; se aborta sin intercambiar nada",
            );
            return Err(DrainError::CoreDidNotExit);
        }
        Ok((pid, start))
    }
}
