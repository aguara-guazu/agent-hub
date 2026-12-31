//! Carries out what the person approved: authority, durable intent, effect and receipt.
//!
//! The caller gives only the intent and its generation: the effect comes from the private store and
//! the adapter is chosen by the kind of the item among a closed list. No model takes part between
//! the authorization and the effect. An effect that fails, or whose receipt is not stored, stays
//! uncertain and is never retried on its own.

use std::sync::Arc;

use hub_gateway::runtime::CallTrace;
use hub_js::{JsValue, parse};
use hub_memory::Reply;
use hub_memory::data::new_id;
use hub_memory::decisions::contract::DecisionError;
use hub_memory::decisions::service::{DecisionService, Gated};
use hub_memory::decisions::store::{Claim, Completion, IntentRow};

use super::tools::{EffectServers, EffectTools};

pub const SUCCEEDED: &str = "succeeded";
/// Refused before anything was written.
pub const REJECTED: &str = "rejected_before_dispatch";
/// Whether it happened is not known.
pub const UNCERTAIN: &str = "uncertain";

/// What became of an effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub state: &'static str,
    pub remote_ref: Option<String>,
    pub error_code: Option<String>,
    /// Kept with the receipt and never told.
    pub result_digest: Option<String>,
}

impl Outcome {
    pub fn succeeded(remote_ref: String) -> Self {
        Self {
            state: SUCCEEDED,
            remote_ref: Some(remote_ref),
            error_code: None,
            result_digest: None,
        }
    }

    pub fn rejected(code: &str) -> Self {
        Self {
            state: REJECTED,
            remote_ref: None,
            error_code: Some(code.to_owned()),
            result_digest: None,
        }
    }

    pub fn uncertain(code: &str) -> Self {
        Self {
            state: UNCERTAIN,
            remote_ref: None,
            error_code: Some(code.to_owned()),
            result_digest: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub intent_id: String,
    pub outcome: Outcome,
}

/// What an adapter knows of the intent it carries out.
pub struct ActionContext {
    pub intent_id: String,
    pub run_id: Option<String>,
    pub operation_key: String,
    /// The server of the catalog set for the intent: guard, reading and writing go through it.
    pub server_id: String,
    pub tools: Arc<dyn EffectTools>,
}

/// One kind of action. The error of a step is the code that goes in the receipt.
pub trait Adapter: Send + Sync {
    fn kind(&self) -> &'static str;

    /// The tools of MCP it may call, checked against the identity before the dispatch. None for an
    /// effect of this machine.
    fn tools(&self) -> &'static [&'static str];

    /// The server the effect is bound to. Without one, only a single server may publish the tools.
    fn server(&self, effect: &JsValue) -> Option<String>;

    /// Whether the content is an effect of this kind.
    fn accepts(&self, effect: &JsValue) -> bool;

    /// Reads and guards only: a failure here means nothing was written.
    fn prepare<'a>(
        &'a self,
        context: &'a ActionContext,
        effect: &'a JsValue,
    ) -> Reply<'a, JsValue, String>;

    /// The only step that has effects. An error is an uncertain result.
    fn execute<'a>(
        &'a self,
        context: &'a ActionContext,
        prepared: &'a JsValue,
    ) -> Reply<'a, Outcome, String>;

    /// Reads only. `None` when there is no conclusive evidence either way.
    fn reconcile<'a>(
        &'a self,
        context: &'a ActionContext,
        effect: &'a JsValue,
    ) -> Reply<'a, Option<Outcome>, String>;
}

enum Server {
    One(String),
    Ambiguous,
    Off,
}

pub struct Executor {
    service: Arc<DecisionService>,
    adapters: Vec<Arc<dyn Adapter>>,
    /// Turned off, nothing is dispatched.
    automations: Arc<dyn Fn() -> bool + Send + Sync>,
    servers: Arc<dyn EffectServers>,
}

impl Executor {
    pub fn new(
        service: Arc<DecisionService>,
        adapters: Vec<Arc<dyn Adapter>>,
        automations: Arc<dyn Fn() -> bool + Send + Sync>,
        servers: Arc<dyn EffectServers>,
    ) -> Self {
        Self {
            service,
            adapters,
            automations,
            servers,
        }
    }

    fn adapter(&self, kind: &str) -> Option<&Arc<dyn Adapter>> {
        self.adapters.iter().find(|adapter| adapter.kind() == kind)
    }

    fn server(&self, adapter: &dyn Adapter, effect: &JsValue) -> Server {
        let bound = adapter.server(effect);
        if adapter.tools().is_empty() {
            return Server::One(bound.unwrap_or_else(|| "local".to_owned()));
        }
        let mut candidates = self.servers.candidates(adapter.tools());
        match bound {
            Some(bound) if candidates.contains(&bound) => Server::One(bound),
            Some(_) => Server::Off,
            None if candidates.len() > 1 => Server::Ambiguous,
            None => candidates.pop().map_or(Server::Off, Server::One),
        }
    }

    fn context(
        &self,
        intent: &IntentRow,
        server_id: String,
    ) -> Result<ActionContext, DecisionError> {
        let run_id = self.service.store.run_of_request(&intent.request_id)?;
        let trace = CallTrace {
            run_id: run_id.clone(),
            intent_id: Some(intent.intent_id.clone()),
            call_id: Some(new_id()),
        };
        Ok(ActionContext {
            intent_id: intent.intent_id.clone(),
            run_id,
            operation_key: intent.operation_key.clone(),
            tools: self.servers.for_server(&server_id, trace),
            server_id,
        })
    }

    pub async fn execute_approved(
        &self,
        intent_id: &str,
        expected_generation: i64,
    ) -> Result<Receipt, DecisionError> {
        let receipt = |outcome| {
            Ok(Receipt {
                intent_id: intent_id.to_owned(),
                outcome,
            })
        };
        if !(self.automations)() {
            return receipt(Outcome::rejected("automations_off"));
        }
        let claimed = self
            .service
            .claim_for_dispatch(intent_id, expected_generation);
        let (intent, generation) = match claimed.await? {
            Gated::Denied => return receipt(Outcome::rejected("authority_unavailable")),
            Gated::Value(Claim::Rejected(code)) => return receipt(Outcome::rejected(&code)),
            Gated::Value(Claim::Claimed { intent, generation }) => (intent, generation),
        };
        let store = &self.service.store;
        let release = |code: &str| {
            store.release_intent(intent_id, generation, code, REJECTED)?;
            receipt(Outcome::rejected(code))
        };

        let Some(adapter) = self.adapter(&intent.kind) else {
            return release("adapter_not_allowed");
        };
        let effect = parse(&intent.effect).ok();
        let Some(effect) = effect.filter(|effect| adapter.accepts(effect)) else {
            return release("invalid_effect");
        };
        let server = match self.server(adapter.as_ref(), &effect) {
            Server::One(server) => server,
            Server::Ambiguous => return release("ambiguous_server"),
            Server::Off => return release("tool_off"),
        };
        let context = self.context(&intent, server)?;
        let prepared = match adapter.prepare(&context, &effect).await {
            Ok(prepared) => prepared,
            Err(code) => return release(&code),
        };

        match store.mark_dispatching(intent_id, generation)? {
            "ok" => {}
            "duplicate_effect" => return release("duplicate_effect"),
            _ => {
                let code = store.intent(intent_id)?.and_then(|row| row.error_code);
                return receipt(Outcome::rejected(code.as_deref().unwrap_or("stale")));
            }
        }

        let outcome = match adapter.execute(&context, &prepared).await {
            Ok(outcome) => outcome,
            Err(code) => Outcome::uncertain(&code),
        };
        let completion = Completion {
            state: outcome.state.to_owned(),
            remote_ref: outcome.remote_ref.clone(),
            result_digest: outcome.result_digest.clone(),
            error_code: outcome.error_code.clone(),
        };
        match store.complete_intent(intent_id, generation, &completion)? {
            true => receipt(outcome),
            false => receipt(Outcome::uncertain("receipt_not_recorded")),
        }
    }

    /// What can be told now of an intent whose result was not known. It writes nothing outside.
    pub async fn reconcile(&self, intent_id: &str) -> Result<Receipt, DecisionError> {
        let receipt = |outcome| {
            Ok(Receipt {
                intent_id: intent_id.to_owned(),
                outcome,
            })
        };
        let Some(intent) = self.service.store.intent(intent_id)? else {
            return receipt(Outcome::rejected("intent_not_found"));
        };
        if intent.state != UNCERTAIN && intent.state != "dispatching" {
            let state = match intent.state.as_str() {
                SUCCEEDED => SUCCEEDED,
                REJECTED => REJECTED,
                _ => UNCERTAIN,
            };
            let filled = |value: Option<String>| value.filter(|value| !value.is_empty());
            return receipt(Outcome {
                state,
                remote_ref: filled(intent.remote_ref),
                error_code: filled(intent.error_code),
                result_digest: None,
            });
        }
        let Some(adapter) = self.adapter(&intent.kind) else {
            return receipt(Outcome::uncertain("adapter_not_allowed"));
        };
        let effect = parse(&intent.effect).ok();
        let Some(effect) = effect.filter(|effect| adapter.accepts(effect)) else {
            return receipt(Outcome::uncertain("invalid_effect"));
        };
        let server = match self.server(adapter.as_ref(), &effect) {
            Server::One(server) => server,
            Server::Ambiguous => return receipt(Outcome::uncertain("ambiguous")),
            Server::Off => return receipt(Outcome::uncertain("tool_off")),
        };
        let context = self.context(&intent, server)?;
        match adapter.reconcile(&context, &effect).await {
            Ok(Some(outcome)) => receipt(outcome),
            Ok(None) => receipt(Outcome::uncertain("no_conclusive_evidence")),
            Err(_) => receipt(Outcome::uncertain("reconcile_failed")),
        }
    }
}
