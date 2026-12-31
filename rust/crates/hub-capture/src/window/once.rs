//! A call of the system without a limit of its own, made in a thread that may stay in it.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

/// The windows whose last call has not returned.
#[derive(Clone, Default)]
pub struct Once(Arc<Mutex<HashSet<u64>>>);

impl Once {
    fn busy(&self) -> MutexGuard<'_, HashSet<u64>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What `work` answers within `patience`. `None` without calling it while the last one for this
    /// window goes on.
    pub fn run<T: Send + 'static>(
        &self,
        window: u64,
        patience: Duration,
        work: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<T> {
        if !self.busy().insert(window) {
            return None;
        }
        let own = self.clone();
        let (tell, told) = mpsc::channel();
        let started = thread::Builder::new().spawn(move || {
            let done = work();
            own.busy().remove(&window);
            let _ = tell.send(done);
        });
        if started.is_err() {
            self.busy().remove(&window);
            return None;
        }
        told.recv_timeout(patience).ok()?
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::Once;

    const SHORT: Duration = Duration::from_millis(50);
    const LONG: Duration = Duration::from_secs(5);

    #[test]
    fn a_window_that_hangs_is_asked_once() {
        let once = Once::default();
        assert_eq!(once.run(1, LONG, || Some('a')), Some('a'));
        let (end, ends) = mpsc::channel::<()>();
        let hung = once.run(1, SHORT, move || ends.recv().ok().map(|()| 'b'));
        assert_eq!(hung, None);
        assert_eq!(once.run(1, LONG, || Some('c')), None);
        assert_eq!(once.run(2, LONG, || Some('d')), Some('d'));
        end.send(()).unwrap_or_default();
        std::thread::sleep(SHORT);
        assert_eq!(once.run(1, LONG, || Some('e')), Some('e'));
        let late = || {
            std::thread::sleep(SHORT * 6);
            Some('f')
        };
        assert_eq!(once.run(3, SHORT, late), None);
    }
}
