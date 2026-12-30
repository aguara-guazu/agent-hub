//! The hub from when it listens to when it stops.

use std::sync::Arc;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_memory::error::Result;
use hub_memory::{Cancel, CancelHandle};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

use super::{Options, Server};
use crate::catalog::retry;
use crate::hub::{Hub, purge};

const PURGE_EVERY: Duration = Duration::from_secs(5 * 60);
/// Between two attempts to open the memory.
const OPEN_EVERY: Duration = Duration::from_secs(5);

/// A hub that attends. Dropping it leaves it on: it has to be stopped.
pub struct Running {
    hub: Arc<Hub>,
    stop: CancelHandle,
    serving: JoinHandle<()>,
    background: JoinSet<()>,
}

/// Opens the memory without waiting for a request, and again while it does not open: meanwhile the
/// interface works and says so.
async fn open(hub: Arc<Hub>) {
    loop {
        match hub.memory.open().await {
            Ok(open) => return open.start(),
            Err(_) => tokio::time::sleep(OPEN_EVERY).await,
        }
    }
}

async fn purge_deleted(hub: Arc<Hub>) {
    loop {
        tokio::time::sleep(PURGE_EVERY).await;
        // What stays goes with the next one.
        let _ = purge(&hub.store, &hub.config.log);
    }
}

impl Running {
    /// `retry_every` is how often a server that did not answer is asked again; zero is never.
    pub fn start(
        hub: Arc<Hub>,
        options: Options,
        retry_every: Duration,
        listener: TcpListener,
    ) -> Result<Self> {
        let (stop, stopping) = Cancel::pair();
        let server = Server::new(hub.clone(), options, stopping);
        let server = server.map_err(|error| ContractError::new(500, error))?;
        let mut background = JoinSet::new();
        background.spawn(open(hub.clone()));
        background.spawn(purge_deleted(hub.clone()));
        if !retry_every.is_zero() {
            background.spawn(retry::forever(hub.clone(), retry_every));
        }
        Ok(Self {
            serving: tokio::spawn(Arc::new(server).serve(listener)),
            hub,
            stop,
            background,
        })
    }

    /// Lets what is in course end, and closes the databases.
    pub async fn stop(mut self) -> Result<()> {
        self.stop.cancel();
        let _ = self.serving.await;
        self.background.shutdown().await;
        self.hub.close().await
    }
}
