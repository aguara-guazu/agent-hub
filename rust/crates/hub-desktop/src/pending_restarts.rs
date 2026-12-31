//! `main.ts`: Claude Desktop reads its tools once, so it may go on with an old list. The person is
//! told when it happened on its own, and starts it again from the tray, the notice or the interface.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_js::JsValue;
use tokio::task::JoinHandle;

use crate::clients::{CLAUDE_DESKTOP, Clients, Outcome};
use crate::i18n::Texts;
use crate::session::{Call, Core, Method};
use crate::{BoxFuture, lock};

const EVERY: Duration = Duration::from_secs(10);

/// What the person is asked before its program is closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub message: String,
    pub detail: String,
    pub accept: String,
    pub decline: String,
}

pub trait Shell: Core {
    /// The core runs and the app is not leaving.
    fn is_available(&self) -> bool;
    /// There is something else to restart, or nothing.
    fn refresh(&self);
    /// A notification whose click asks to restart.
    fn offer(&self, title: String, body: String);
    fn tell(&self, title: String, body: String);
    fn confirm(&self, question: Question) -> BoxFuture<'_, bool>;
}

struct Pending {
    agent: String,
    snapshot: String,
    /// `None` when it is not known what changed.
    changes: Option<JsValue>,
}

#[derive(Default)]
struct State {
    pending: Option<Pending>,
    /// Skills each client was already told of: only a new one is told again.
    offered: HashMap<String, HashSet<String>>,
}

pub struct PendingRestarts {
    shell: Arc<dyn Shell>,
    clients: Clients,
    texts: Arc<Texts>,
    /// The start of an update that nobody asked for tells nothing.
    silent: bool,
    state: Mutex<State>,
    restarting: AtomicBool,
    clock: Mutex<Option<JoinHandle<()>>>,
}

fn text(value: Option<&JsValue>) -> String {
    match value {
        Some(JsValue::String(text)) => text.to_string_lossy(),
        _ => String::new(),
    }
}

fn names(changes: &JsValue, kind: &str, change: &str) -> Vec<String> {
    match changes.get(kind).and_then(|of| of.get(change)) {
        Some(JsValue::Array(names)) => names.iter().map(|name| text(Some(name))).collect(),
        _ => Vec::new(),
    }
}

/// Frees the restart in course when it ends or is dropped.
struct Restarting<'a>(&'a AtomicBool);

impl<'a> Restarting<'a> {
    fn begin(busy: &'a AtomicBool) -> Option<Self> {
        (!busy.swap(true, Ordering::SeqCst)).then_some(Self(busy))
    }
}

impl Drop for Restarting<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl PendingRestarts {
    pub fn new(shell: Arc<dyn Shell>, clients: Clients, texts: Arc<Texts>, silent: bool) -> Self {
        Self {
            shell,
            clients,
            texts,
            silent,
            state: Mutex::default(),
            restarting: AtomicBool::new(false),
            clock: Mutex::default(),
        }
    }

    /// A client goes on with an old list.
    pub fn is_pending(&self) -> bool {
        lock(&self.state).pending.is_some()
    }

    pub fn start(self: &Arc<Self>) {
        let restarts = Arc::downgrade(self);
        let clock = tokio::spawn(async move {
            loop {
                tokio::time::sleep(EVERY).await;
                let Some(restarts) = restarts.upgrade() else {
                    break;
                };
                tokio::spawn(async move { restarts.poll().await });
            }
        });
        if let Some(before) = lock(&self.clock).replace(clock) {
            before.abort();
        }
    }

    pub fn close(&self) {
        if let Some(clock) = lock(&self.clock).take() {
            clock.abort();
        }
    }

    async fn asked(&self) -> Option<Vec<JsValue>> {
        let call = Call {
            path: "/api/local/pending-restarts".to_owned(),
            method: Method::GET,
            headers: Vec::new(),
            body: None,
        };
        let answered = self.shell.call(call).await.ok()?;
        match hub_js::parse(&answered.body) {
            Ok(JsValue::Array(list)) if answered.ok() => Some(list),
            _ => None,
        }
    }

    /// Asks the core. A failure leaves what was known.
    pub async fn poll(&self) {
        if !self.shell.is_available() {
            return;
        }
        let Some(list) = self.asked().await else {
            return;
        };
        let found = list.iter().find(|entry| {
            let kind = text(entry.get("cli_kind"));
            kind == CLAUDE_DESKTOP && self.clients.can_restart(&kind)
        });
        let pending = found.map(|entry| Pending {
            agent: text(entry.get("agent_id")),
            snapshot: text(entry.get("snapshot_hash")),
            changes: entry
                .get("changes")
                .filter(|changes| **changes != JsValue::Null)
                .cloned(),
        });
        let (moved, fresh) = self.keep(pending);
        if moved {
            self.shell.refresh();
        }
        if fresh.is_empty() || !self.clients.is_running(CLAUDE_DESKTOP).await {
            return;
        }
        let skills = fresh.join(", ");
        let say = |key: &str| {
            let key = format!("clientRestart.{key}");
            self.texts.many(&key, fresh.len(), &[("skills", &skills)])
        };
        let (title, body) = (say("skillInstalled"), say("skillInstalledBody"));
        self.shell.offer(title, body);
    }

    /// Whether there is another list to load, and the skills that nobody was told of yet.
    fn keep(&self, pending: Option<Pending>) -> (bool, Vec<String>) {
        let mut state = lock(&self.state);
        let snapshot = |pending: &Option<Pending>| {
            let pending = pending.as_ref();
            pending.map_or_else(String::new, |pending| pending.snapshot.clone())
        };
        let moved = snapshot(&state.pending) != snapshot(&pending);
        state.pending = pending;
        let State { pending, offered } = &mut *state;
        let Some(pending) = pending else {
            // It already loaded the list of now: the next change is told again.
            offered.clear();
            return (moved, Vec::new());
        };
        let own = pending.changes.as_ref();
        let own = own.map(|changes| names(changes, "skills", "auto"));
        let own = own.filter(|own| !self.silent && !own.is_empty());
        let Some(own) = own else {
            return (moved, Vec::new());
        };
        let offered = offered.entry(pending.agent.clone()).or_default();
        let fresh = own.iter().filter(|name| !offered.contains(*name));
        let fresh: Vec<String> = fresh.cloned().collect();
        offered.extend(own);
        (moved, fresh)
    }

    fn described(&self, changes: Option<&JsValue>) -> String {
        let parts = changes.map(|changes| {
            let part = |kind: &str, change: &str, key: &str| {
                let list = names(changes, kind, change);
                let key = format!("clientRestart.{key}");
                let list = (!list.is_empty()).then(|| list.join(", "))?;
                Some(self.texts.text(&key, &[("list", &list)]))
            };
            let parts = [
                part("skills", "added", "skillsAdded"),
                part("skills", "changed", "skillsChanged"),
                part("skills", "removed", "skillsRemoved"),
                part("servers", "added", "serversAdded"),
                part("servers", "removed", "serversRemoved"),
            ];
            parts.into_iter().flatten().collect::<Vec<_>>().join("; ")
        });
        let parts = parts.filter(|parts| !parts.is_empty());
        parts.unwrap_or_else(|| self.texts.text("clientRestart.changesGeneric", &[]))
    }

    /// Asks the person, restarts it and tells how it went.
    pub async fn confirm(&self) {
        if self.restarting.load(Ordering::SeqCst) {
            return;
        }
        let say = |key: &str| self.texts.text(&format!("clientRestart.{key}"), &[]);
        let detail = {
            let state = lock(&self.state);
            state.pending.as_ref().map(|pending| {
                let changes = self.described(pending.changes.as_ref());
                let key = "clientRestart.confirmDetailPending";
                self.texts.text(key, &[("changes", &changes)])
            })
        };
        let question = Question {
            message: say("confirmTitle"),
            detail: detail.unwrap_or_else(|| say("confirmDetail")),
            accept: say("confirmAccept"),
            decline: say("confirmDecline"),
        };
        if !self.shell.confirm(question).await {
            return;
        }
        let Some(_restarting) = Restarting::begin(&self.restarting) else {
            return;
        };
        let outcome = self.clients.restart(CLAUDE_DESKTOP, &self.texts).await;
        let title = if outcome.ok { "restarted" } else { "failed" };
        self.shell.tell(say(title), outcome.detail);
    }

    /// What the interface asks, which already asked the person.
    pub async fn restart(&self, kind: &str) -> Outcome {
        let Some(_restarting) = Restarting::begin(&self.restarting) else {
            return Outcome {
                ok: false,
                detail: self.texts.text("clientRestart.alreadyRunning", &[]),
            };
        };
        self.clients.restart(kind, &self.texts).await
    }
}
