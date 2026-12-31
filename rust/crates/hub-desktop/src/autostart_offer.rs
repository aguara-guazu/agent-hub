//! `autostart-offer.ts`: offers once to open the app when the person enters, when the first thing is
//! scheduled. The clock only runs with the app open.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::BoxFuture;
use crate::modules::schedules::feed::Event;

pub trait Offer: Send + Sync {
    fn is_enabled(&self) -> bool;
    fn enable(&self);
    fn was_offered(&self) -> bool;
    fn mark_offered(&self);
    /// `true` when the person accepts.
    fn ask(&self) -> BoxFuture<'_, bool>;
}

pub struct AutostartOffer {
    offer: Arc<dyn Offer>,
    asking: AtomicBool,
}

struct Asking<'a>(&'a AtomicBool);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl AutostartOffer {
    pub fn new(offer: Arc<dyn Offer>) -> Self {
        Self {
            offer,
            asking: AtomicBool::new(false),
        }
    }

    /// Whoever scheduled it.
    pub async fn consider(&self, events: &[Event]) {
        if !events.iter().any(|event| event.kind == "schedule.created")
            || self.asking.swap(true, Ordering::SeqCst)
        {
            return;
        }
        let _asking = Asking(&self.asking);
        if self.offer.was_offered() || self.offer.is_enabled() {
            return;
        }
        self.offer.mark_offered();
        if self.offer.ask().await {
            self.offer.enable();
        }
    }
}
