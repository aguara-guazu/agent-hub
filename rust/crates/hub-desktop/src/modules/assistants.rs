//! `modules/assistants/desktop.ts`: shows what the assistants want to tell, one notice at a time, and
//! tells the core that it was shown.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::{Host, Notice, Rounds, send};
use crate::lock;
use crate::session::Method;

const EVERY: Duration = Duration::from_secs(15);

struct Reader {
    host: Arc<dyn Host>,
    /// Tells this app apart from others that may claim the notices.
    consumer: String,
    stopped: AtomicBool,
    /// The one shown whose receipt the core has not taken.
    shown: Mutex<Option<Value>>,
}

pub struct AssistantNotices {
    reader: Arc<Reader>,
    rounds: Arc<Rounds>,
}

impl AssistantNotices {
    pub fn new(host: Arc<dyn Host>, consumer: String) -> Self {
        let reader = Arc::new(Reader {
            host,
            consumer,
            stopped: AtomicBool::new(false),
            shown: Mutex::new(None),
        });
        let asked = reader.clone();
        let rounds = Rounds::new(EVERY, move || {
            let reader = asked.clone();
            Box::pin(async move {
                if reader.listens() {
                    reader.read().await;
                }
            })
        });
        Self {
            reader,
            rounds: Arc::new(rounds),
        }
    }

    pub async fn poll(&self) {
        self.rounds.round().await;
    }

    pub fn start(&self) {
        self.reader.stopped.store(false, Ordering::SeqCst);
        self.rounds.start();
    }

    pub fn close(&self) {
        self.reader.stopped.store(true, Ordering::SeqCst);
        self.rounds.close();
    }
}

impl Reader {
    fn listens(&self) -> bool {
        !self.stopped.load(Ordering::SeqCst) && self.host.is_available()
    }

    /// `None` when the core did not take it.
    async fn acknowledge(&self) -> Option<()> {
        let Some(shown) = lock(&self.shown).clone() else {
            return Some(());
        };
        let receipt = ["revision", "delivery_id"]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), shown.get(key)?.clone())));
        let receipt = Value::Object(receipt.collect::<Map<_, _>>());
        let id = shown.get("id").and_then(Value::as_str).unwrap_or_default();
        let path = format!("/api/assistants/notices/{id}/seen");
        let answered = send(&*self.host, Method::POST, path, &receipt).await.ok()?;
        answered.ok().then(|| *lock(&self.shown) = None)
    }

    async fn read(&self) -> Option<()> {
        // First the receipt that is missing, also when its matter was settled meanwhile.
        self.acknowledge().await?;
        if !self.listens() {
            return None;
        }
        let path = "/api/assistants/notices/claim".to_owned();
        let consumer = json!({ "consumer": self.consumer });
        let answered = send(&*self.host, Method::POST, path, &consumer)
            .await
            .ok()?;
        if !answered.ok() || !self.listens() {
            return None;
        }
        let body: Value = serde_json::from_str(&answered.body).ok()?;
        let notice = body.get("items")?.get(0)?;
        let text = |key: &str| Some(notice.get(key)?.as_str()?.to_owned());
        let shown = self.host.show(Notice {
            title: text("title")?,
            body: text("body")?,
            route: text("route")?,
        });
        if !shown {
            return None;
        }
        *lock(&self.shown) = Some(notice.clone());
        self.acknowledge().await
    }
}
