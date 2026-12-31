//! What stays after an answer, in case it is asked for again soon.

use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::{Mutex, MutexGuard, watch};
use tokio::time::timeout;

pub struct Kept<T> {
    one: Mutex<Option<T>>,
    idle: Duration,
    used: watch::Sender<u64>,
    own: Weak<Self>,
}

/// Where it stays. There is none for who asks while another answer is in course.
pub type Place<'a, T> = Option<MutexGuard<'a, Option<T>>>;

impl<T: Send + 'static> Kept<T> {
    pub fn new(idle: Duration) -> Arc<Self> {
        Arc::new_cyclic(|own| Self {
            one: Mutex::default(),
            idle,
            used: watch::Sender::new(0),
            own: own.clone(),
        })
    }

    /// Whoever looks at a page does not wait for a long document.
    pub fn place(&self) -> Place<'_, T> {
        self.one.try_lock().ok()
    }

    /// Leaves it for the next one, or gives it back when it has no place.
    pub fn leave(&self, place: Place<'_, T>, one: T) -> Option<T> {
        let Some(mut place) = place else {
            return Some(one);
        };
        *place = Some(one);
        drop(place);
        self.used.send_modify(|used| *used += 1);
        let (own, mut used) = (self.own.clone(), self.used.subscribe());
        let idle = self.idle;
        tokio::spawn(async move {
            if timeout(idle, used.changed()).await.is_ok() {
                return;
            }
            let Some(own) = own.upgrade() else { return };
            if let Ok(mut one) = own.one.try_lock() {
                one.take();
            }
        });
        None
    }

    pub async fn close(&self) {
        self.one.lock().await.take();
    }
}
