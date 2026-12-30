//! `SharedNetwork` of `sharing/network.ts`: the swarm, the topics of the shared projects and the
//! connections with the hubs that hold them.
//!
//! One update runs at a time, holding [`Inner::state`]; who asks for a tick during one waits for
//! it instead of starting another.

mod connection;
mod extension;
mod swarm;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, array, boolean, object, string};
use hub_js::JsValue;
use hub_net::{DEFAULT_BOOTSTRAP, NetworkConfig, NetworkTopic, SwarmConnection, digest};
use serde_json::{Value, json};
use tokio::sync::{OwnedMutexGuard, mpsc, oneshot};
use tokio::task::JoinHandle;

use connection::{Command, Shared, locked, serve};
use swarm::Swarm;

pub use extension::{Extension, ExtensionTopic, Peer};

use crate::cancel::{Cancel, CancelHandle};
use crate::data::{js, object as value};
use crate::error::{Error, Result};
use crate::jobs::Wake;
use crate::sharing::policy::{active, member};
use crate::sharing::publications::{apply_pending, in_transaction, sync_sources};
use crate::sql::{count, one, texts};
use crate::store::Store;

const TICK: Duration = Duration::from_secs(10);
/// How often the service tries to start the network.
const KEEP: Duration = Duration::from_secs(5);
/// A project nobody is connected for is looked up again this soon, and then less often: two first
/// announcements at once can both find nothing, and the swarm only repeats a lookup after minutes.
const FIRST_LOOKUP_MS: i64 = 10_000;
const NEXT_LOOKUP_MS: i64 = 30_000;
const MAX_PEERS: usize = 32;
const SOURCE_BATCH: usize = 50;
const SOURCE_RETRY_MS: i64 = 60_000;
const SETTING: &str = "sharing-network";
const RECONCILE_PENDING: &str = "p2p-reconcile-pending";
const TOPIC_PROTOCOL: &str = "agenthub-sharing-v1";
const UNSYNCED: &str = "No se pudo sincronizar";
const UNAVAILABLE: &str = "La red P2P no está disponible; se reintentará";
const UNRECONCILED: &str = "No se pudo asociar un canal entre hubs; se reintentará";
const UNREFRESHED: &str = "No se pudo renovar el descubrimiento P2P; se reintentará";

fn ipv4(value: &Value) -> Result<bool, &'static str> {
    let address = value.as_str().unwrap_or_default();
    Ok(address.parse::<std::net::Ipv4Addr>().is_ok())
}

/// `networkSettingsSchema`.
pub(crate) static SETTINGS: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("enabled", boolean().optional()),
        ("bootstrap", array(string().min(1).max(300)).max(20)),
        (
            "bind_host",
            string()
                .refine_with(ipv4, "Invalid IPv4 address")
                .default("0.0.0.0"),
        ),
    ])
    .strict()
});

/// How this hub enters the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Empty stands for the public nodes of the DHT.
    pub bootstrap: Vec<String>,
    pub bind_host: String,
}

impl Settings {
    fn parse(input: Option<&Value>) -> Result<Self> {
        let parsed = SETTINGS.parse(input).map_err(ContractError::from)?;
        let bootstrap = parsed["bootstrap"].as_array().into_iter().flatten();
        Ok(Self {
            bootstrap: bootstrap
                .filter_map(|node| node.as_str().map(str::to_owned))
                .collect(),
            bind_host: parsed["bind_host"].as_str().unwrap_or("0.0.0.0").to_owned(),
        })
    }

    /// As it is stored and shown: networking cannot be turned off here.
    fn json(&self) -> JsValue {
        let nodes = self.bootstrap.iter().map(|node| js(node.as_str()));
        value([
            ("enabled", JsValue::Bool(true)),
            ("bootstrap", JsValue::Array(nodes.collect())),
            ("bind_host", js(self.bind_host.as_str())),
        ])
    }
}

struct Entry {
    commands: mpsc::UnboundedSender<Command>,
    cancel: CancelHandle,
    shared: Arc<Mutex<Shared>>,
    task: Option<JoinHandle<()>>,
}

impl Entry {
    fn peer(&self) -> Option<Peer> {
        locked(&self.shared).peer.clone()
    }

    fn destroy(&self) {
        if let Some(peer) = self.peer() {
            peer.destroy();
        }
        self.cancel.cancel();
    }
}

struct Lookup {
    topic: ExtensionTopic,
    next: i64,
}

/// What one update at a time changes.
#[derive(Default)]
struct State {
    swarm: Option<Swarm>,
    /// Next lookup of each joined project.
    projects: BTreeMap<String, i64>,
    extension: Vec<Lookup>,
    next_source_sync: Option<i64>,
    seen_changes: Option<u64>,
}

type Observer = dyn Fn(&str) + Send + Sync;

pub(crate) struct Inner {
    store: Store,
    changes: Arc<Wake>,
    extension: Option<Arc<dyn Extension>>,
    state: Arc<tokio::sync::Mutex<State>>,
    joined: Mutex<BTreeSet<String>>,
    connections: Mutex<BTreeMap<u64, Entry>>,
    next_connection: AtomicU64,
    stopped: AtomicBool,
    dirty: AtomicBool,
    /// A restored hub is comparing its logs: the network runs although that is still pending.
    reconciling: AtomicBool,
    last_error: Mutex<Option<String>>,
    timer: Mutex<Option<CancelHandle>>,
    receipts: OnceLock<Box<Observer>>,
}

impl Inner {
    pub(super) fn joined(&self) -> BTreeSet<String> {
        locked(&self.joined).clone()
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(super) fn set_error(&self, error: Option<String>) {
        *locked(&self.last_error) = error;
    }

    /// The `message` of a receipt that was just stored.
    pub(super) fn receipt(&self, message: &str) {
        if let Some(observer) = self.receipts.get() {
            observer(message);
        }
    }

    fn switched_on(&self) -> bool {
        let switches = &self.store.context.switches;
        switches.enabled(ModuleId::Memory) && switches.enabled(ModuleId::Sharing)
    }

    fn pending(&self) -> Result<bool> {
        let pending = self.store.context.vault.read(RECONCILE_PENDING)?;
        Ok(pending.is_some_and(|pending| crate::data::truthy(Some(pending.expose()))))
    }

    fn enabled(&self) -> bool {
        let clear = self.reconciling.load(Ordering::Acquire) || matches!(self.pending(), Ok(false));
        self.switched_on() && clear
    }

    fn live(&self) -> Vec<(u64, mpsc::UnboundedSender<Command>, Peer)> {
        locked(&self.connections)
            .iter()
            .filter_map(|(id, entry)| {
                let peer = entry.peer().filter(|peer| !peer.closed())?;
                Some((*id, entry.commands.clone(), peer))
            })
            .collect()
    }

    fn destroy_all(&self) {
        for entry in locked(&self.connections).values() {
            entry.destroy();
        }
    }

    fn accept(self: &Arc<Self>, connection: SwarmConnection, noise: [u8; 32]) {
        if self.stopped() {
            return;
        }
        let number = self.next_connection.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (commands, received) = mpsc::unbounded_channel();
        let (cancel, cancelled) = Cancel::pair();
        // Held while the task starts, so that it cannot remove itself before it is here.
        let mut connections = locked(&self.connections);
        let inner = self.clone();
        let state = shared.clone();
        let task = tokio::spawn(async move {
            serve(
                inner.clone(),
                connection,
                noise,
                number,
                state,
                received,
                cancelled,
            )
            .await;
            locked(&inner.connections).remove(&number);
        });
        connections.insert(
            number,
            Entry {
                commands,
                cancel,
                shared,
                task: Some(task),
            },
        );
    }

    async fn settings(&self) -> Result<Settings> {
        let stored = self
            .store
            .read(|sql| {
                let query = "SELECT value FROM settings WHERE key=$1";
                let row = one(sql, query, &[SETTING.into()])?;
                Ok(row
                    .map(|row| row.json("value").map(|value| value.cloned()))
                    .transpose()?
                    .flatten())
            })
            .await?;
        let stored = stored.filter(|value| *value != JsValue::Null);
        let stored = stored.map_or_else(|| json!({ "bootstrap": [] }), |value| value.to_serde());
        Settings::parse(Some(&stored))
    }

    async fn start_swarm(self: &Arc<Self>, settings: &Settings) -> Result<Option<Swarm>> {
        in_transaction(&self.store, |book| book.identity().map(|_| ())).await?;
        let bootstrap = match settings.bootstrap.is_empty() {
            true => DEFAULT_BOOTSTRAP.map(str::to_owned).to_vec(),
            false => settings.bootstrap.clone(),
        };
        let config = NetworkConfig {
            bootstrap,
            bind_host: settings.bind_host.clone(),
            max_peers: MAX_PEERS,
        };
        let noise = Arc::new(OnceLock::new());
        let (inner, key) = (Arc::downgrade(self), noise.clone());
        // Each lifetime of the network has its own transport key: reusing the one of a process
        // that died routes reconnections into its stale session. The signed `hello` binds it to
        // the identity of the hub.
        let started = Swarm::start(config, move |connection| {
            if let (Some(inner), Some(noise)) = (inner.upgrade(), key.get()) {
                inner.accept(connection, *noise);
            }
        })
        .await;
        match started {
            Ok(swarm) => {
                // No connection arrives before a topic is joined.
                let _ = noise.set(swarm.public_key);
                Ok(Some(swarm))
            }
            Err(_) => {
                self.set_error(Some(UNAVAILABLE.to_owned()));
                Ok(None)
            }
        }
    }

    fn follow_extension(&self, state: &mut State, wanted: Vec<ExtensionTopic>) {
        let now = self.store.context.clock.now_ms();
        let mut held = std::mem::take(&mut state.extension);
        for topic in wanted {
            let same = |lookup: &Lookup| {
                lookup.topic.topic == topic.topic
                    && lookup.topic.server == topic.server
                    && lookup.topic.client == topic.client
            };
            let next = match held.iter().position(same) {
                Some(at) => held.swap_remove(at).next,
                None => {
                    let wait = match topic.refresh_ms {
                        0 => NEXT_LOOKUP_MS,
                        refresh => refresh,
                    };
                    now.saturating_add(wait)
                }
            };
            state.extension.push(Lookup { topic, next });
        }
    }

    /// The topics to hold, without those in `except`.
    fn topics(state: &State, except: &BTreeSet<[u8; 32]>) -> Vec<NetworkTopic> {
        let projects = state.projects.keys().map(|id| NetworkTopic {
            topic: project_topic(id),
            server: true,
            client: true,
        });
        let extension = state.extension.iter().map(|lookup| NetworkTopic {
            topic: lookup.topic.topic,
            server: lookup.topic.server,
            client: lookup.topic.client,
        });
        let all = projects.chain(extension);
        all.filter(|topic| !except.contains(&topic.topic)).collect()
    }

    /// Looks topics up again with a new discovery.
    async fn rejoin(&self, state: &State, again: &BTreeSet<[u8; 32]>) {
        let Some(swarm) = &state.swarm else {
            return;
        };
        let left = swarm.reconcile(Self::topics(state, again)).await;
        let joined = swarm.reconcile(Self::topics(state, &BTreeSet::new())).await;
        if left.is_err() || joined.is_err() {
            self.set_error(Some(UNREFRESHED.to_owned()));
        }
    }

    async fn update(self: &Arc<Self>, state: &mut State) -> Result<()> {
        let clock = self.store.context.clock.clone();
        let retry_due = state
            .next_source_sync
            .is_some_and(|at| clock.now_ms() >= at);
        let changes = self.changes.count();
        let moved = state.seen_changes.replace(changes) != Some(changes);
        if self.dirty.swap(false, Ordering::AcqRel) | moved || retry_due {
            match sync_sources(&self.store, None, SOURCE_BATCH).await {
                Ok(synced) => state.next_source_sync = synced.retry_at,
                Err(error) => {
                    self.dirty.store(true, Ordering::Release);
                    let retry = clock.now_ms().saturating_add(SOURCE_RETRY_MS);
                    state.next_source_sync = Some(retry);
                    return Err(error);
                }
            }
        }
        let settings = self.settings().await?;
        let projects = self
            .store
            .read(|sql| {
                let rows = sql.query("SELECT id FROM shared_projects WHERE enabled=1", &[])?;
                Ok(texts(&rows, "id"))
            })
            .await?;
        // A failed read keeps the topics of the extension instead of leaving all of them.
        let extension = match &self.extension {
            Some(extension) => extension.topics().await.ok(),
            None => Some(Vec::new()),
        };
        if state.swarm.as_ref().is_some_and(|swarm| !swarm.alive()) {
            state.swarm = None;
            state.projects.clear();
        }
        if state.swarm.is_none() {
            let nothing = extension.as_ref().is_none_or(Vec::is_empty);
            if projects.is_empty() && nothing {
                return Ok(());
            }
            state.swarm = self.start_swarm(&settings).await?;
            if state.swarm.is_none() {
                return Ok(());
            }
        }
        match extension {
            Some(wanted) => self.follow_extension(state, wanted),
            None => {
                let message = "No se pudieron leer los canales entre hubs; se reintentará";
                self.set_error(Some(message.to_owned()));
            }
        }
        let wanted: BTreeSet<String> = projects.into_iter().collect();
        let held: BTreeSet<String> = state.projects.keys().cloned().collect();
        let changed = wanted != held;
        state.projects.retain(|id, _| wanted.contains(id));
        let first = clock.now_ms().saturating_add(FIRST_LOOKUP_MS);
        for id in &wanted {
            state.projects.entry(id.clone()).or_insert(first);
        }
        locked(&self.joined).clone_from(&wanted);
        if let Some(swarm) = &state.swarm {
            let topics = Self::topics(state, &BTreeSet::new());
            if swarm.reconcile(topics).await.is_err() {
                self.set_error(Some(UNAVAILABLE.to_owned()));
            }
        }
        // The `hello` of a connection lists the projects it was opened with.
        if changed {
            self.destroy_all();
        }
        for (_, commands, _) in self.live() {
            let (done, offered) = oneshot::channel();
            if commands.send(Command::Offer(done)).is_ok() {
                let _ = offered.await;
            }
        }
        self.look_up_again(state).await;
        if let Some(extension) = &self.extension {
            let peers = self.live().into_iter().map(|(_, _, peer)| peer).collect();
            if extension.tick(peers).await.is_err() {
                let message = "No se pudo sincronizar un canal entre hubs; se reintentará";
                self.set_error(Some(message.to_owned()));
            }
        }
        apply_pending(&self.store).await?;
        Ok(())
    }

    async fn look_up_again(&self, state: &mut State) {
        let now = self.store.context.clock.now_ms();
        let connected: BTreeSet<String> = locked(&self.connections)
            .values()
            .filter_map(|entry| {
                let shared = locked(&entry.shared);
                let live = shared.peer.as_ref().is_some_and(|peer| !peer.closed());
                live.then(|| shared.projects.clone())
            })
            .flatten()
            .collect();
        let mut again = BTreeSet::new();
        for (id, next) in &mut state.projects {
            if now >= *next && !connected.contains(id) {
                *next = now.saturating_add(NEXT_LOOKUP_MS);
                again.insert(project_topic(id));
            }
        }
        for lookup in &mut state.extension {
            if lookup.topic.refresh_ms > 0 && now >= lookup.next {
                lookup.next = now.saturating_add(lookup.topic.refresh_ms);
                again.insert(lookup.topic.topic);
            }
        }
        if !again.is_empty() {
            self.rejoin(state, &again).await;
        }
    }

    /// Runs an update in its own task: dropping the caller does not cut it in half.
    async fn run(self: &Arc<Self>, mut state: OwnedMutexGuard<State>) {
        let inner = self.clone();
        let done = tokio::spawn(async move {
            if let Err(error) = inner.update(&mut state).await {
                let message = match error {
                    Error::Refused(error) => error.message,
                    Error::Store(_) => UNSYNCED.to_owned(),
                };
                inner.set_error(Some(message));
            }
        });
        if done.await.is_err() {
            self.set_error(Some(UNSYNCED.to_owned()));
        }
    }
}

/// The topic the hubs of a project find each other by.
fn project_topic(id: &str) -> [u8; 32] {
    let hex = digest(&value([
        ("project", js(id)),
        ("protocol", js(TOPIC_PROTOCOL)),
    ]));
    let mut topic = [0; 32];
    for (at, byte) in topic.iter_mut().enumerate() {
        let pair = hex.get(at * 2..at * 2 + 2).unwrap_or_default();
        *byte = u8::from_str_radix(pair, 16).unwrap_or_default();
    }
    topic
}

/// The network of the shared projects. Cloning it gives another handle to the same one.
#[derive(Clone)]
pub struct SharedNetwork {
    inner: Arc<Inner>,
}

impl SharedNetwork {
    /// `changes` moves when something a project publishes may have changed.
    pub fn new(store: Store, changes: Arc<Wake>, extension: Option<Arc<dyn Extension>>) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                changes,
                extension,
                state: Arc::default(),
                joined: Mutex::default(),
                connections: Mutex::default(),
                next_connection: AtomicU64::new(1),
                stopped: AtomicBool::new(false),
                dirty: AtomicBool::new(true),
                reconciling: AtomicBool::new(false),
                last_error: Mutex::default(),
                timer: Mutex::default(),
                receipts: OnceLock::new(),
            }),
        }
    }

    /// Who hears the `message` of each receipt a peer brought. Only the first call counts.
    pub fn observe_receipts(&self, observer: impl Fn(&str) + Send + Sync + 'static) {
        let _ = self.inner.receipts.set(Box::new(observer));
    }

    /// Whether the switches are on and nothing restored waits to be compared.
    pub fn enabled(&self) -> bool {
        self.inner.enabled()
    }

    async fn tick_after(&self, sync: bool) {
        let inner = &self.inner;
        if sync {
            inner.dirty.store(true, Ordering::Release);
        }
        if !inner.enabled() || inner.stopped() {
            return;
        }
        match inner.state.clone().try_lock_owned() {
            Ok(state) => inner.run(state).await,
            Err(_) => drop(inner.state.lock().await),
        }
    }

    /// Looks at the sources, the topics and the connections now.
    pub async fn tick(&self) {
        self.tick_after(true).await;
    }

    pub async fn start(&self) {
        let inner = &self.inner;
        let running = || locked(&inner.timer).is_some();
        if !inner.enabled() || inner.stopped() || running() {
            return;
        }
        self.tick().await;
        let mut timer = locked(&inner.timer);
        if !inner.enabled() || inner.stopped() || timer.is_some() {
            return;
        }
        let (cancel, cancelled) = Cancel::pair();
        *timer = Some(cancel);
        let network = Arc::downgrade(inner);
        tokio::spawn(async move {
            while cancelled.or(tokio::time::sleep(TICK)).await.is_some() {
                let Some(inner) = network.upgrade() else {
                    break;
                };
                SharedNetwork { inner }.tick_after(false).await;
            }
        });
    }

    /// Tries to start every few seconds, as the service does while it listens.
    pub(crate) async fn keep(&self, cancel: Cancel) {
        while cancel.or(self.start()).await.is_some()
            && cancel.or(tokio::time::sleep(KEEP)).await.is_some()
        {}
    }

    /// Releases a restored hub that stopped before its release finished.
    pub(crate) async fn release_restored(&self) {
        let inner = &self.inner;
        if inner.switched_on()
            && matches!(inner.pending(), Ok(true))
            && let Err(error) = self.resume_network().await
        {
            inner.set_error(Some(match error {
                Error::Refused(error) => error.message,
                Error::Store(_) => UNSYNCED.to_owned(),
            }));
        }
    }

    pub async fn resume(&self) {
        self.inner.stopped.store(false, Ordering::Release);
        self.start().await;
    }

    pub async fn stop(&self) {
        let inner = &self.inner;
        inner.stopped.store(true, Ordering::Release);
        if let Some(timer) = locked(&inner.timer).take() {
            timer.cancel();
        }
        inner.destroy_all();
        let mut state = inner.state.lock().await;
        inner.destroy_all();
        let tasks: Vec<JoinHandle<()>> = locked(&inner.connections)
            .values_mut()
            .filter_map(|entry| entry.task.take())
            .collect();
        for task in tasks {
            let _ = task.await;
        }
        if let Some(swarm) = state.swarm.take() {
            swarm.shutdown().await;
        }
        state.projects.clear();
        state.extension.clear();
        locked(&inner.joined).clear();
        locked(&inner.connections).clear();
    }

    /// Resumes and has every connected peer compare its logs with ours. Returns how many did.
    pub async fn reconcile(&self) -> Result<usize> {
        self.resume().await;
        drop(self.inner.state.lock().await);
        let online = self.inner.live().into_iter();
        let waiting: Vec<_> = online
            .filter(|(_, _, peer)| peer.positions)
            .filter_map(|(_, commands, _)| {
                let (done, exchanged) = oneshot::channel();
                commands
                    .send(Command::Exchange(done))
                    .ok()
                    .map(|()| exchanged)
            })
            .collect();
        let count = waiting.len();
        let mut failure = None;
        for exchanged in waiting {
            // A connection that ended meanwhile has nothing left to compare.
            if let Ok(Err(error)) = exchanged.await {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(count), Err)
    }

    /// To be called after a shared project was imported or its members changed: the extension may
    /// now tell which project a channel belongs to.
    pub(crate) async fn memberships_changed(&self) {
        if let Some(extension) = &self.inner.extension
            && extension.reconcile_projects().await.is_err()
        {
            self.inner.set_error(Some(UNRECONCILED.to_owned()));
        }
    }

    /// Lets the extension drop what it keeps of this network, once it is not used again.
    pub(crate) fn close_extension(&self) {
        if let Some(extension) = &self.inner.extension {
            extension.close();
        }
    }

    /// Authenticated peers connected now.
    pub fn peers(&self) -> Vec<Peer> {
        let live = self.inner.live().into_iter();
        live.map(|(_, _, peer)| peer).collect()
    }

    /// A full update after the one running, so that topics changed before the call are applied.
    pub async fn refresh(&self) {
        drop(self.inner.state.lock().await);
        self.tick().await;
    }

    /// Looks a topic of the extension up again at once. A topic not joined yet gets a full update.
    pub async fn redial(&self, topic: [u8; 32]) {
        let inner = &self.inner;
        let mut state = inner.state.clone().lock_owned().await;
        if inner.stopped() || state.swarm.is_none() {
            return;
        }
        let joined = state.extension.iter().any(|held| held.topic.topic == topic);
        if joined {
            inner.rejoin(&state, &BTreeSet::from([topic])).await;
        } else if inner.update(&mut state).await.is_err() {
            inner.set_error(Some(UNREFRESHED.to_owned()));
        }
    }

    pub async fn settings(&self) -> Result<Settings> {
        self.inner.settings().await
    }

    /// Stores the settings and starts over with them.
    pub async fn configure(&self, raw: Option<&JsValue>) -> Result<JsValue> {
        let settings = Settings::parse(raw.map(JsValue::to_serde).as_ref())?;
        self.stop().await;
        let stored = settings.json();
        crate::sql::write(&self.inner.store.context.db, move |sql| {
            sql.query(
                "INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET \
                 value=excluded.value",
                &[SETTING.into(), hub_store::Param::Json(stored)],
            )?;
            Ok(())
        })
        .await?;
        self.resume().await;
        self.status().await
    }

    /// The settings, the peers of each project and how far each one read it.
    pub async fn status(&self) -> Result<JsValue> {
        let inner = &self.inner;
        let joined = inner.joined();
        let connections: Vec<_> = locked(&inner.connections)
            .values()
            .filter_map(|entry| {
                let shared = locked(&entry.shared);
                let peer = shared.peer.as_ref().filter(|peer| !peer.closed())?;
                Some((
                    peer.identity.id.clone(),
                    shared.projects.clone(),
                    shared.transfers.clone(),
                ))
            })
            .collect();
        let local = in_transaction(&inner.store, |book| {
            Ok(book.identity()?.public().id.clone())
        })
        .await?;
        let mut peers = Vec::new();
        for (remote, projects, transfers) in &connections {
            for project in projects.iter().filter(|id| joined.contains(*id)) {
                let transfer = transfers.get(project).copied().unwrap_or_default();
                let member_id = remote.clone();
                let (id, remote, local) = (project.clone(), remote.clone(), local.clone());
                let counted = in_transaction(&inner.store, move |book| {
                    let Ok(found) = book.get(&id) else {
                        return Ok(None);
                    };
                    let open = active(member(&found.policy, &remote), book.now_ms)
                        && active(member(&found.policy, &local), book.now_ms)
                        && found.conflict.as_deref().is_none_or(str::is_empty)
                        && found.enabled;
                    if !open {
                        return Ok(None);
                    }
                    // The sequence is shared by every project: rows are counted, not divided.
                    let row = one(
                        book.sql,
                        "SELECT count(*) AS total, COALESCE(sum(CASE WHEN seq <= $2 THEN 1 ELSE 0 \
                         END),0) AS confirmed FROM shared_events WHERE project_id=$1",
                        &[
                            id.as_str().into(),
                            hub_store::Param::Integer(transfer.acknowledged),
                        ],
                    )?;
                    let total = count(row.as_ref(), "total");
                    Ok(Some((total, count(row.as_ref(), "confirmed"))))
                })
                .await?;
                let Some((total, confirmed)) = counted else {
                    continue;
                };
                let state = match transfer.pulling {
                    false => "waiting",
                    true if confirmed < total => "syncing",
                    true => "synced",
                };
                peers.push(value([
                    ("project_id", js(project.as_str())),
                    ("member_id", js(member_id)),
                    ("total", JsValue::Number(total)),
                    ("confirmed", JsValue::Number(confirmed)),
                    ("state", js(state)),
                ]));
            }
        }
        let error = locked(&inner.last_error).clone();
        Ok(value([
            ("settings", inner.settings().await?.json()),
            ("connected_peers", JsValue::Number(connections.len() as f64)),
            ("projects", JsValue::Number(joined.len() as f64)),
            ("peers", JsValue::Array(peers)),
            ("error", error.map_or(JsValue::Null, js)),
        ]))
    }

    /// The explicit release of a restored hub: compares what it has and then takes the gate off.
    pub async fn resume_network(&self) -> Result<JsValue> {
        let inner = &self.inner;
        inner.reconciling.store(true, Ordering::Release);
        let released = async {
            if let Some(extension) = &inner.extension {
                extension.restore().await?;
            }
            // Every new authenticated connection repeats the exchange, so peers offline now are
            // compared later.
            if self.reconcile().await? == 0 {
                let log = &inner.store.context.log;
                log.event("backup", "p2p_reconcile_offline", &[]);
            }
            inner.store.context.vault.delete(RECONCILE_PENDING)?;
            Ok::<_, Error>(())
        }
        .await;
        if released.is_err() {
            self.stop().await;
        }
        inner.reconciling.store(false, Ordering::Release);
        released?;
        self.follow_switches().await?;
        Ok(value([("resumed", JsValue::Bool(true))]))
    }

    async fn follow_switches(&self) -> Result<()> {
        if !self.inner.enabled() {
            self.stop().await;
            return Ok(());
        }
        if let Some(extension) = &self.inner.extension {
            extension.reconcile_projects().await?;
        }
        self.resume().await;
        Ok(())
    }

    /// To be called after a switch moved.
    pub async fn refresh_switches(&self) -> Result<()> {
        let inner = &self.inner;
        if !inner.reconciling.load(Ordering::Acquire) && inner.switched_on() && inner.pending()? {
            return self.resume_network().await.map(|_| ());
        }
        self.follow_switches().await
    }

    /// Stops or takes up again the synchronization of one project.
    pub async fn set_paused(&self, project_id: &str, paused: bool) -> Result<JsValue> {
        let id = project_id.to_owned();
        in_transaction(&self.inner.store, move |book| {
            book.get(&id)?;
            book.sql.query(
                "UPDATE shared_projects SET enabled=$2 WHERE id=$1",
                &[id.as_str().into(), hub_store::Param::Bool(!paused)],
            )?;
            Ok(())
        })
        .await?;
        self.tick().await;
        if !paused && let Some(extension) = &self.inner.extension {
            extension.reconcile_projects().await?;
        }
        Ok(value([("paused", JsValue::Bool(paused))]))
    }
}
