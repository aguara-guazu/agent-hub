//! The authority gate in front of the private store.
//!
//! Memory is asynchronous and the store is not, so the authority of the artifact is asked here
//! before `decisions.sqlite` is touched: on a reply, before an intent is claimed, and before
//! proposing again. Anything but `live` denies.

use std::sync::Arc;

use crate::decisions::contract::{ConsumeResult, DecisionRequestInput, Result};
use crate::decisions::store::{Claim, DecisionStore, IntentRow, OwnerInput, Prepared, ReplyInput};
use crate::module::Reply;

/// Reads the authority of an artifact: `live`, `unavailable` or `unknown`. Resolved by run; with a
/// reference, the reader checks that it belongs to that artifact.
pub trait ArtifactAuthority: Send + Sync {
    fn authority<'a>(
        &'a self,
        run_id: &'a str,
        decision_request: Option<&'a str>,
    ) -> Reply<'a, String>;
}

#[derive(Debug)]
pub enum Gated<T> {
    Value(T),
    /// The authority is unavailable.
    Denied,
}

pub struct DecisionService {
    pub store: Arc<DecisionStore>,
    authority: Arc<dyn ArtifactAuthority>,
}

impl DecisionService {
    pub fn new(store: Arc<DecisionStore>, authority: Arc<dyn ArtifactAuthority>) -> Self {
        Self { store, authority }
    }

    /// Only when the reader says `live` and the store knows the request.
    pub async fn live(&self, request_id: &str) -> Result<bool> {
        let Some(run) = self.store.run_of_request(request_id)? else {
            return Ok(false);
        };
        if self.store.authority_of(request_id)? != "verified" {
            return Ok(false);
        }
        Ok(self.run_live(&run, Some(request_id)).await)
    }

    async fn run_live(&self, run_id: &str, decision_request: Option<&str>) -> bool {
        let read = self.authority.authority(run_id, decision_request).await;
        read.is_ok_and(|authority| authority == "live")
    }

    pub async fn prepare_decision(&self, input: &DecisionRequestInput) -> Result<Gated<Prepared>> {
        if !self.run_live(&input.run_id, None).await {
            return Ok(Gated::Denied);
        }
        Ok(Gated::Value(self.store.prepare_decision(input)?))
    }

    pub async fn process_reply(&self, input: &ReplyInput) -> Result<Gated<ConsumeResult>> {
        let request = self.store.request_of_binding(&input.binding_id)?;
        if let Some(request) = request
            && self.live(&request).await?
        {
            return Ok(Gated::Value(self.store.consume_reply(input)?));
        }
        Ok(Gated::Denied)
    }

    /// Approval or rejection of the owner from the app, behind the same gate as a channel reply.
    pub async fn process_owner(&self, input: &OwnerInput) -> Result<Gated<ConsumeResult>> {
        if !self.live(&input.request_id).await? {
            return Ok(Gated::Denied);
        }
        Ok(Gated::Value(self.store.consume_owner(input)?))
    }

    /// Without current authority the intent is not claimed and stays untouched.
    pub async fn claim_for_dispatch(
        &self,
        intent_id: &str,
        expected_generation: i64,
    ) -> Result<Gated<Claim>> {
        let request = self.store.request_of_intent(intent_id)?;
        if let Some(request) = request
            && self.live(&request).await?
        {
            let claim = self.store.claim_intent(intent_id, expected_generation)?;
            return Ok(Gated::Value(claim));
        }
        Ok(Gated::Denied)
    }

    pub async fn claim_follow_up(
        &self,
        request_id: &str,
        project_id: &str,
        consumer: &str,
    ) -> Result<Gated<&'static str>> {
        let request = self.store.public_request(request_id)?;
        let usable = !matches!(request.state.as_str(), "revoked" | "superseded" | "expired")
            && hub_js::parse_date(&request.expires_at)
                .is_some_and(|expires| expires > self.store.clock());
        if !usable || !self.live(request_id).await? {
            return Ok(Gated::Denied);
        }
        let claim = self
            .store
            .claim_follow_up(request_id, project_id, consumer)?;
        Ok(Gated::Value(claim))
    }

    /// Proposing again takes current authority; the store blocks what is uncertain on approval.
    pub async fn can_repropose(&self, request_id: &str) -> Result<bool> {
        self.live(request_id).await
    }

    /// Pending intents with current authority, for the dispatch cycle.
    pub async fn dispatchable(&self) -> Result<Vec<IntentRow>> {
        let mut ready = Vec::new();
        for intent in self.store.pending_intents()? {
            if self.live(&intent.request_id).await? {
                ready.push(intent);
            }
        }
        Ok(ready)
    }
}
