//! What the decisions ask of the artifacts of the runs.

use super::store::Ledger;
use crate::decisions::contract::{DecisionError, PublicState, PublicStateSink};
use crate::decisions::service::ArtifactAuthority;
use crate::error::Result;
use crate::module::Reply;
use crate::sql;
use crate::store::Store;

#[derive(Clone)]
pub struct Artifacts {
    pub store: Store,
}

impl Artifacts {
    async fn ledger<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Ledger<'_, '_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let context = &self.store.context;
        let now = context.clock.now_ms();
        sql::write(&context.db, move |sql| run(&Ledger::new(sql, now))).await
    }
}

impl ArtifactAuthority for Artifacts {
    fn authority<'a>(
        &'a self,
        run_id: &'a str,
        decision_request: Option<&'a str>,
    ) -> Reply<'a, String> {
        let (run, reference) = (run_id.to_owned(), decision_request.map(str::to_owned));
        Box::pin(async move {
            let authority = self
                .ledger(move |ledger| ledger.artifact_authority(&run, reference.as_deref()))
                .await?;
            Ok(authority)
        })
    }
}

impl PublicStateSink for Artifacts {
    fn set(&self, entry: PublicState) -> Reply<'_, (), DecisionError> {
        Box::pin(async move {
            self.ledger(move |ledger| {
                ledger.set_item_state(
                    &entry.run_id,
                    entry.ordinal,
                    &entry.kind,
                    Some(&entry.effect_digest),
                    None,
                    entry.state,
                )
            })
            .await?;
            Ok(())
        })
    }
}
