//! What the person does in the app with the latest decision request of a run. Nothing it answers
//! holds the approval code; the authority is the exact digest of what was shown.

use std::sync::{Arc, OnceLock};

use hub_js::{JsValue, iso_string};
use hub_memory::data::{js, object};
use hub_memory::decisions::contract::{DecisionError, PublicDecisionRequest, Result};
use hub_memory::decisions::service::{DecisionService, Gated};
use hub_memory::decisions::store::OwnerInput;
use hub_memory::schedules::store::Ledger;
use hub_memory::sql;
use hub_memory::store::Store;

const WORKLOG: &str = "jira_worklog";
const STEP_SECONDS: f64 = 1800.0;
/// How long a proposed again request lives: as long as the one the runtime creates.
const PROPOSED_FOR_MS: i64 = 36 * 60 * 60_000;

#[derive(Debug)]
pub enum ReviewError {
    /// A status and a code the app can tell apart.
    Refused(u16, &'static str),
    Failed(DecisionError),
}

impl From<DecisionError> for ReviewError {
    fn from(error: DecisionError) -> Self {
        Self::Failed(error)
    }
}

impl From<hub_memory::error::Error> for ReviewError {
    fn from(error: hub_memory::error::Error) -> Self {
        Self::Failed(error.into())
    }
}

type Answer<T> = std::result::Result<T, ReviewError>;

fn refused<T>(status: u16, code: &'static str) -> Answer<T> {
    Err(ReviewError::Refused(status, code))
}

/// Called after items are approved, so that they do not wait for the next cycle of the clock.
pub type Approved = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;

pub struct Review {
    pub service: Arc<DecisionService>,
    /// Where the artifacts of the runs are.
    pub store: Store,
    pub approved: Approved,
}

fn items(request: &PublicDecisionRequest) -> JsValue {
    let items = request.items.iter().map(|item| {
        object([
            ("ordinal", js(item.ordinal)),
            ("kind", js(item.kind.as_str())),
            ("summary", js(item.summary.as_str())),
            ("state", js(item.state.as_str())),
            ("effect_digest", js(item.effect_digest.as_str())),
        ])
    });
    JsValue::Array(items.collect())
}

fn shown(request: &PublicDecisionRequest) -> Vec<(&'static str, JsValue)> {
    vec![
        ("request_id", js(request.request_id.as_str())),
        ("revision", js(request.revision)),
        ("state", js(request.state.as_str())),
        ("expires_at", js(request.expires_at.as_str())),
        ("digest", js(request.canonical_digest.as_str())),
    ]
}

fn numbers(list: &[i64]) -> JsValue {
    JsValue::Array(list.iter().map(|one| js(*one)).collect())
}

impl Review {
    fn latest(&self, run_id: &str) -> Result<Option<PublicDecisionRequest>> {
        let requests = self.service.store.requests_of_run(run_id)?;
        Ok(requests.into_iter().next())
    }

    fn required(&self, run_id: &str) -> Answer<PublicDecisionRequest> {
        match self.latest(run_id)? {
            Some(request) => Ok(request),
            None => refused(404, "no_decision"),
        }
    }

    fn mutation(&self, request_id: &str, extra: Vec<(&'static str, JsValue)>) -> Answer<JsValue> {
        let request = self.service.store.public_request(request_id)?;
        let mut entries = shown(&request);
        entries.push(("items", items(&request)));
        entries.extend(extra);
        let entries = entries.into_iter();
        Ok(JsValue::Object(
            entries.map(|(name, value)| (name.into(), value)).collect(),
        ))
    }

    async fn live(&self, request_id: &str) -> Answer<()> {
        match self.service.live(request_id).await? {
            true => Ok(()),
            false => refused(409, "authority_unavailable"),
        }
    }

    pub async fn view(&self, run_id: &str) -> Answer<Option<JsValue>> {
        let Some(request) = self.latest(run_id)? else {
            return Ok(None);
        };
        let authority = if self.service.live(&request.request_id).await? {
            "verified"
        } else {
            "authority_unavailable"
        };
        let mut entries = shown(&request);
        entries.push(("authority", js(authority)));
        entries.push(("items", items(&request)));
        let entries = entries.into_iter();
        Ok(Some(JsValue::Object(
            entries.map(|(name, value)| (name.into(), value)).collect(),
        )))
    }

    pub async fn decide(
        &self,
        run_id: &str,
        approve: bool,
        ordinals: Vec<i64>,
        digest: String,
    ) -> Answer<JsValue> {
        let request = self.required(run_id)?;
        let input = OwnerInput {
            request_id: request.request_id.clone(),
            approve,
            ordinals,
            digest: Some(digest),
        };
        let Gated::Value(result) = self.service.process_owner(&input).await? else {
            return refused(409, "authority_unavailable");
        };
        match result.outcome.as_str() {
            "approved" | "rejected" => {}
            "expired" => return refused(409, "expired"),
            "revoked" => return refused(409, "revoked"),
            "superseded" => return refused(409, "superseded"),
            "locked" => return refused(409, "locked"),
            "digest_mismatch" => return refused(409, "digest_mismatch"),
            _ => return refused(409, "bad_selection"),
        }
        let mut extra = Vec::new();
        if let Some(approved) = &result.approved {
            if !approved.is_empty()
                && let Some(kick) = self.approved.get()
            {
                kick();
            }
            let ordinals: Vec<_> = approved.iter().map(|item| item.ordinal).collect();
            extra.push(("approved", numbers(&ordinals)));
        }
        if let Some(rejected) = &result.rejected {
            extra.push(("rejected", numbers(rejected)));
        }
        if !result.blocked_uncertain.is_empty() {
            extra.push(("blocked_uncertain", numbers(&result.blocked_uncertain)));
        }
        self.mutation(&request.request_id, extra)
    }

    /// The artifact points to the request that replaces the one it had.
    async fn repoint(&self, run_id: &str, old: &str, new: &str) -> Answer<()> {
        let (run, old, new) = (run_id.to_owned(), old.to_owned(), new.to_owned());
        let now = self.store.context.clock.now_ms();
        let moved = sql::write(&self.store.context.db, move |sql| {
            Ledger::new(sql, now).replace_decision_ref(&run, &old, &new)
        })
        .await?;
        match moved {
            true => Ok(()),
            false => refused(409, "authority_unavailable"),
        }
    }

    /// Changes the time of a pending worklog.
    pub async fn revise(&self, run_id: &str, ordinal: i64, seconds: f64) -> Answer<JsValue> {
        let request = self.required(run_id)?;
        if seconds.fract() != 0.0 || seconds < STEP_SECONDS || seconds % STEP_SECONDS != 0.0 {
            return refused(400, "bad_value");
        }
        self.live(&request.request_id).await?;
        let store = &self.service.store;
        let item = store.item_effect(&request.request_id, ordinal)?;
        let effect = item.and_then(|(kind, state, effect)| match effect {
            JsValue::Object(entries) if kind == WORKLOG && state == "pending" => Some(entries),
            _ => None,
        });
        let Some(mut effect) = effect else {
            return refused(409, "not_revisable");
        };
        let timed = effect.iter_mut().find(|(name, value)| {
            name.to_string_lossy() == "seconds" && matches!(value, JsValue::Number(_))
        });
        let Some((_, value)) = timed else {
            return refused(409, "not_revisable");
        };
        *value = JsValue::Number(seconds);
        let effect = JsValue::Object(effect);
        let revised = store.revise_request(&request.request_id, ordinal, &effect, None);
        let revised = match revised {
            Ok((revised, _)) => revised,
            Err(error) => {
                return refused(
                    409,
                    match error.code() {
                        Some("request_not_open") => "locked",
                        Some("request_has_pending_dispatch") => "pending_dispatch",
                        _ => "not_revisable",
                    },
                );
            }
        };
        self.repoint(run_id, &request.request_id, &revised).await?;
        self.mutation(&revised, Vec::new())
    }

    pub async fn repropose(&self, run_id: &str) -> Answer<JsValue> {
        let request = self.required(run_id)?;
        self.live(&request.request_id).await?;
        let until = self.store.context.clock.now_ms() + PROPOSED_FOR_MS;
        let until = iso_string(until).unwrap_or_default();
        let proposed = self
            .service
            .store
            .repropose_request(&request.request_id, &until);
        let proposed = match proposed {
            Ok((proposed, ..)) => proposed,
            Err(error) if error.code() == Some("not_reproposable") => {
                return refused(409, "not_reproposable");
            }
            Err(error) => return Err(error.into()),
        };
        self.repoint(run_id, &request.request_id, &proposed).await?;
        self.mutation(&proposed, Vec::new())
    }

    /// Closes the uncertain deliveries of a channel so that it can be sent again; how many.
    pub fn release_delivery(&self, run_id: &str, integration: &str) -> Answer<usize> {
        let Some(request) = self.latest(run_id)? else {
            return Ok(0);
        };
        let store = &self.service.store;
        Ok(store.close_uncertain_deliveries(&request.request_id, integration)?)
    }
}
