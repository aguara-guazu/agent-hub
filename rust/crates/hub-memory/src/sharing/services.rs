//! What runs in the background for the shared projects: the network and the update hints, with the
//! part of the life of the service that starts and stops them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use hub_contracts::modules::ModuleId;
use tokio::task::JoinHandle;

use crate::cancel::{Cancel, CancelHandle};
use crate::error::Result;
use crate::jobs::Wake;
use crate::sharing::network::{Extension, SharedNetwork};
use crate::sharing::update_hint::UpdateHints;
use crate::store::Store;

pub(crate) struct Services {
    pub network: SharedNetwork,
    pub hints: UpdateHints,
    keeper: Mutex<Option<(CancelHandle, JoinHandle<()>)>>,
    /// The network was stopped by a pause, so a resume takes it up again.
    paused: AtomicBool,
}

impl Services {
    pub fn new(store: Store, changes: Arc<Wake>, extension: Option<Arc<dyn Extension>>) -> Self {
        let network = SharedNetwork::new(store.clone(), changes, extension);
        let hints = UpdateHints::new(store);
        let heard = hints.clone();
        network.observe_receipts(move |message| heard.observe(message));
        Self {
            network,
            hints,
            keeper: Mutex::default(),
            paused: AtomicBool::new(false),
        }
    }

    /// Releases a restored hub that was left pending, and then keeps the network started.
    pub fn keep(&self) {
        let mut keeper = self.keeper.lock().unwrap_or_else(PoisonError::into_inner);
        if keeper.is_some() {
            return;
        }
        let (stop, stopping) = Cancel::pair();
        let network = self.network.clone();
        let task = tokio::spawn(async move {
            if stopping.or(network.release_restored()).await.is_none() {
                return;
            }
            network.keep(stopping).await;
        });
        *keeper = Some((stop, task));
    }

    pub async fn close(&self) {
        let keeper = self.keeper.lock();
        let keeper = keeper.unwrap_or_else(PoisonError::into_inner).take();
        if let Some((stop, task)) = keeper {
            stop.cancel();
            let _ = task.await;
        }
        self.network.stop().await;
        self.network.close_extension();
    }

    pub async fn pause(&self) {
        if self.network.enabled() {
            // Marked before the wait: who asks has a deadline, and the resume that follows it has
            // to start the network again.
            self.paused.store(true, Ordering::Release);
            // Its own task, so that the stop ends even past that deadline.
            let network = self.network.clone();
            let _ = tokio::spawn(async move { network.stop().await }).await;
        }
    }

    pub async fn resume(&self) {
        if self.paused.swap(false, Ordering::AcqRel) {
            self.network.resume().await;
        }
    }

    pub async fn modules_changed(&self, changed: ModuleId) -> Result<()> {
        match changed {
            ModuleId::Sharing | ModuleId::Memory => self.network.refresh_switches().await,
            _ => Ok(()),
        }
    }
}
