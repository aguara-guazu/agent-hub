//! What is done with each member, one thing after another in the order in which it was asked for.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{Mutex as Turns, OwnedMutexGuard};

#[derive(Debug, Default)]
pub(super) struct Lines(Mutex<HashMap<String, Arc<Turns<()>>>>);

impl Lines {
    /// Waits for whoever came before. The turn ends with what it gives.
    pub async fn turn(&self, member: &str) -> OwnedMutexGuard<()> {
        let line = {
            let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            lines.retain(|_, line| Arc::strong_count(line) > 1);
            lines.entry(member.to_owned()).or_default().clone()
        };
        line.lock_owned().await
    }
}
