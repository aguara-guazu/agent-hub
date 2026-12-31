//! A question that several ask at once and is answered once for all of them.

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Mutex;

pub struct Shared<T> {
    answered: AtomicU64,
    last: Mutex<Option<T>>,
}

impl<T> Default for Shared<T> {
    fn default() -> Self {
        Self {
            answered: AtomicU64::new(0),
            last: Mutex::const_new(None),
        }
    }
}

impl<T: Clone> Shared<T> {
    /// What `work` gives, or what the work that was in course gave.
    pub async fn ask(&self, work: impl Future<Output = T>) -> T {
        let before = self.answered.load(Ordering::SeqCst);
        let mut last = self.last.lock().await;
        let another = self.answered.load(Ordering::SeqCst) != before;
        if let Some(answer) = last.as_ref().filter(|_| another) {
            return answer.clone();
        }
        let answer = work.await;
        *last = Some(answer.clone());
        self.answered.fetch_add(1, Ordering::SeqCst);
        answer
    }
}
