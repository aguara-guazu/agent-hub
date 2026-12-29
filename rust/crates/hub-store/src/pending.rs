//! Result of work running on a database thread, awaitable from any executor or blocked on.

use crate::functions::locked;
use crate::{Error, Result};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};

enum Slot<T> {
    Waiting(Option<Waker>),
    Done(Result<T>),
    Taken,
}

struct Shared<T> {
    slot: Mutex<Slot<T>>,
    ready: Condvar,
}

pub struct Pending<T>(Arc<Shared<T>>);

/// The completing side; dropping it unanswered reports a closed database.
pub(crate) struct Promise<T>(Option<Arc<Shared<T>>>);

fn closed() -> Error {
    Error::rejected("La base de memoria se cerró")
}

pub(crate) fn channel<T>() -> (Promise<T>, Pending<T>) {
    let shared = Arc::new(Shared {
        slot: Mutex::new(Slot::Waiting(None)),
        ready: Condvar::new(),
    });
    (Promise(Some(shared.clone())), Pending(shared))
}

impl<T> Shared<T> {
    fn finish(&self, result: Result<T>) {
        let previous = std::mem::replace(&mut *locked(&self.slot), Slot::Done(result));
        self.ready.notify_all();
        if let Slot::Waiting(Some(waker)) = previous {
            waker.wake();
        }
    }
}

impl<T> Promise<T> {
    pub(crate) fn complete(mut self, result: Result<T>) {
        if let Some(shared) = self.0.take() {
            shared.finish(result);
        }
    }
}

impl<T> Drop for Promise<T> {
    fn drop(&mut self) {
        if let Some(shared) = self.0.take() {
            shared.finish(Err(closed()));
        }
    }
}

impl<T> Pending<T> {
    pub(crate) fn failed(error: Error) -> Self {
        let (promise, pending) = channel();
        promise.complete(Err(error));
        pending
    }

    /// Blocks the calling thread; asynchronous callers await instead.
    pub fn wait(self) -> Result<T> {
        let mut slot = locked(&self.0.slot);
        loop {
            match std::mem::replace(&mut *slot, Slot::Taken) {
                Slot::Done(result) => return result,
                Slot::Taken => return Err(closed()),
                waiting @ Slot::Waiting(_) => *slot = waiting,
            }
            if crate::database::in_commit_hook() {
                return Err(Error::rejected("database_reentrant"));
            }
            slot = self
                .0
                .ready
                .wait(slot)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

impl<T> Future for Pending<T> {
    type Output = Result<T>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut slot = locked(&self.0.slot);
        match std::mem::replace(&mut *slot, Slot::Taken) {
            Slot::Done(result) => Poll::Ready(result),
            Slot::Taken => Poll::Ready(Err(closed())),
            Slot::Waiting(_) => {
                *slot = Slot::Waiting(Some(context.waker().clone()));
                Poll::Pending
            }
        }
    }
}
