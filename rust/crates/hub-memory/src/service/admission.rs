//! Whether new work may start. An update and a backup close it for a moment.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use hub_contracts::ContractError;
use hub_store::Param;

use crate::Context;
use crate::data::{js, new_id, object};
use crate::error::Result;

/// One that nobody opens again opens itself, so that whoever closed it cannot leave the hub
/// refusing work. An update holds it ten minutes at most.
const MAX_CLOSED_MS: i64 = 11 * 60_000;
/// The row the job queue looks at in the statement that takes a job.
const SETTING: &str = "update_admission";

/// Work that would be lost or repeated if the hub stopped in the middle of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Work {
    Fleet,
    Schedule,
    Job,
    Sync,
    Backup,
}

#[derive(Default)]
struct State {
    closed: Option<(String, i64)>,
    active: HashMap<Work, usize>,
}

pub struct Admission {
    context: Context,
    state: Mutex<State>,
    /// The row is written in the order in which the gate moved.
    publishing: tokio::sync::Mutex<()>,
}

/// Counts as active until it is dropped.
pub struct Permit<'a> {
    admission: &'a Admission,
    work: Work,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.admission.state();
        if let Some(active) = state.active.get_mut(&self.work) {
            *active = active.saturating_sub(1);
        }
    }
}

impl Admission {
    pub fn new(context: Context) -> Self {
        Self {
            context,
            state: Mutex::default(),
            publishing: tokio::sync::Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn holder(&self, state: &State) -> Option<String> {
        let now = self.context.clock.now_ms();
        let closed = state.closed.as_ref().filter(|(_, until)| now < *until);
        closed.map(|(token, _)| token.clone())
    }

    /// Takes away what a hub that did not get to open it again left written.
    pub async fn forget_previous(&self) -> Result<()> {
        self.publish().await
    }

    /// Nothing starts once this is called. It fails when it is already closed, or when the job
    /// queue could not be told, and then it stays open.
    pub async fn close(&self) -> Result<String> {
        let token = new_id();
        {
            let mut state = self.state();
            if self.holder(&state).is_some() {
                let message = "La compuerta de admisión ya está cerrada";
                return Err(ContractError::coded(409, message, "already_draining").into());
            }
            state.closed = Some((token.clone(), self.deadline()));
        }
        if let Err(error) = self.publish().await {
            self.reopen(&token).await.ok();
            return Err(error);
        }
        Ok(token)
    }

    fn deadline(&self) -> i64 {
        self.context.clock.now_ms() + MAX_CLOSED_MS
    }

    /// Whether `token` still holds it, now for as long as at the start.
    pub async fn renew(&self, token: &str) -> Result<bool> {
        {
            let mut state = self.state();
            if self.holder(&state).as_deref() != Some(token) {
                return Ok(false);
            }
            state.closed = Some((token.to_owned(), self.deadline()));
        }
        self.publish().await?;
        Ok(true)
    }

    /// Whether `token` held it. Another one does not open it.
    pub async fn reopen(&self, token: &str) -> Result<bool> {
        {
            let mut state = self.state();
            if state.closed.as_ref().map(|(held, _)| held.as_str()) != Some(token) {
                return Ok(false);
            }
            state.closed = None;
        }
        self.publish().await?;
        Ok(true)
    }

    /// Whether it is open and the job queue knows. Another one may hold it.
    pub async fn confirm_open(&self) -> bool {
        !self.is_closed() && self.publish().await.is_ok()
    }

    async fn publish(&self) -> Result<()> {
        let _turn = self.publishing.lock().await;
        let closed = self.state().closed.clone();
        let what = match closed {
            Some(_) => "el cierre",
            None => "la reapertura",
        };
        let written = self.write(closed).await;
        if let Err(error) = &written {
            let line = format!("[admission] no se pudo publicar {what} al worker: {error}");
            self.context.signals.log(&line);
        }
        written
    }

    async fn write(&self, closed: Option<(String, i64)>) -> Result<()> {
        let db = &self.context.db;
        match closed {
            Some((token, until)) => {
                let until = hub_js::JsValue::Number(until as f64);
                let value = object([("token", js(token)), ("until", until)]);
                let query = "INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO \
                             UPDATE SET value=excluded.value";
                db.query(query, vec![SETTING.into(), Param::Json(value)])
                    .await?;
            }
            None => {
                let query = "DELETE FROM settings WHERE key=$1";
                db.query(query, vec![SETTING.into()]).await?;
            }
        }
        self.context.signals.wake_jobs();
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.holder(&self.state()).is_some()
    }

    /// For short work that a stop must not cut.
    pub fn enter(&self, work: Work) -> Result<Permit<'_>, ContractError> {
        let mut state = self.state();
        if self.holder(&state).is_some() {
            let message = "Agent Hub se está actualizando; reintente en unos segundos";
            return Err(ContractError::coded(503, message, "draining"));
        }
        *state.active.entry(work).or_default() += 1;
        drop(state);
        Ok(Permit {
            admission: self,
            work,
        })
    }

    /// The ones in course, except those of `other`.
    pub fn active_except(&self, other: Option<Work>) -> usize {
        let state = self.state();
        let counted = state.active.iter();
        counted
            .filter(|(work, _)| Some(**work) != other)
            .map(|(_, active)| active)
            .sum()
    }
}
