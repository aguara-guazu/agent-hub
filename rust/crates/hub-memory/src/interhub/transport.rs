//! `interhub/transport.ts`: the channels between hubs on the connections of the shared projects.
//!
//! Every member hub joins the topic of its channel, so members form a mesh; each one also keeps the
//! whole signed log and serves it to any member. The protocols are the ones of `hub-net`; here they
//! meet the database and the network. Nothing on the way of a frame waits for the network to be
//! updated: the update may be waiting for the very connection that brought the frame.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use hub_contracts::interhub::InterhubChatPayload;
use hub_contracts::{ContractError, Secret};
use hub_js::{JsValue, parse_date};
use hub_net::{
    ConnectionId, DecodedFrame, INVALID_JOIN_MESSAGE, JoinCoordinator, JoinLeader, JoinPeer,
    JoinResult, JoinSchedule, JoinStep, NetError, OfferCoordinator, OutgoingJoin, ReceivedFrame,
    SyncEngine, SyncReply, channel_topic, check_frame, code_key, digest, random_key,
    rendezvous_topic,
};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use super::chat;
use super::network::{self, chat_kind};
use super::replica::{Completed, JOINING, Joining, Replica, reason};
use crate::agents::access::iso;
use crate::agents::between_hubs::REMOTE;
use crate::agents::chat::Chat;
use crate::agents::presence::presence;
use crate::data::{js, new_id, object as value, string as string_of};
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::sharing::network::{Extension, ExtensionTopic, Peer, SharedNetwork};
use crate::sharing::projects::{Book, net};
use crate::sql::{one, text};
use crate::store::Store;

const REFRESH_MISSING_MS: i64 = 30_000;
const REFRESH_JOIN_MS: i64 = 3_000;
const JOIN_POLL: Duration = Duration::from_millis(500);
const TOUCH_MS: i64 = 5_000;
const ANNOUNCE_AFTER_MS: [u64; 2] = [50, 1_000];
const FLUSH_AFTER: Duration = Duration::from_millis(150);

fn locked<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `join timeout`; only a test process may shorten it.
fn join_timeout() -> Duration {
    let testing = std::env::var("NODE_ENV").is_ok_and(|value| value == "test");
    let shortened = testing
        .then(|| std::env::var("AGENTHUB_INTERHUB_JOIN_MS").ok())
        .flatten()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0);
    Duration::from_millis(shortened.unwrap_or(hub_contracts::interhub::INTERHUB_JOIN_TIMEOUT_MS))
}

fn topic_bytes(hex: &str) -> [u8; 32] {
    let mut topic = [0; 32];
    for (at, byte) in topic.iter_mut().enumerate() {
        let pair = hex.get(at * 2..at * 2 + 2).unwrap_or_default();
        *byte = u8::from_str_radix(pair, 16).unwrap_or_default();
    }
    topic
}

fn contract(error: NetError) -> ContractError {
    ContractError::new(error.status, error.message.as_str())
}

/// A join waiting for the hub that created the channel.
struct PendingJoin {
    topic: [u8; 32],
    outgoing: OutgoingJoin,
    joining: Arc<Joining>,
    /// Connections already asked, with the hub of each one.
    attempted: Mutex<HashMap<ConnectionId, String>>,
    requests: Mutex<HashSet<String>>,
    schedule: Mutex<JoinSchedule>,
    settle: Mutex<Option<oneshot::Sender<Result<Completed>>>>,
}

impl PendingJoin {
    fn settle(&self, outcome: Result<Completed>) {
        if let Some(settle) = locked(&self.settle).take() {
            let _ = settle.send(outcome);
        }
    }
}

/// Takes the join out of the list however the wait ends.
struct Waiting<'a> {
    hub: &'a Interhub,
    topic: [u8; 32],
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        locked(&self.hub.joins_pending).remove(&self.topic);
        self.hub.topics_changed();
    }
}

pub struct Interhub {
    pub(super) replica: Arc<Replica>,
    me: Weak<Interhub>,
    joins: JoinCoordinator<Replica>,
    sync: SyncEngine<Replica>,
    offers: OfferCoordinator<Replica>,
    network: Mutex<Option<SharedNetwork>>,
    joins_pending: Mutex<HashMap<[u8; 32], Arc<PendingJoin>>>,
    touched: Mutex<HashMap<String, i64>>,
    flushing: tokio::sync::Mutex<()>,
    flush_again: AtomicBool,
    listener: Mutex<Option<AbortHandle>>,
}

impl Interhub {
    /// To be handed to [`crate::sharing::network::SharedNetwork`] as its extension and then given
    /// that network with [`Interhub::attach`].
    pub fn new(store: Store, chat: Chat) -> Arc<Self> {
        let replica = Replica::new(store, chat);
        let hub = Arc::new_cyclic(|me| Self {
            joins: JoinCoordinator::new(Arc::clone(&replica)),
            sync: SyncEngine::new(Arc::clone(&replica)),
            offers: OfferCoordinator::new(Arc::clone(&replica)),
            replica: Arc::clone(&replica),
            me: me.clone(),
            network: Mutex::default(),
            joins_pending: Mutex::default(),
            touched: Mutex::default(),
            flushing: tokio::sync::Mutex::default(),
            flush_again: AtomicBool::new(false),
            listener: Mutex::default(),
        });
        let me = Arc::downgrade(&hub);
        replica.on_announce(Box::new(move || {
            if let Some(hub) = me.upgrade() {
                hub.announce_soon();
            }
        }));
        let me = Arc::downgrade(&hub);
        replica.on_imported(Box::new(move || {
            if let Some(hub) = me.upgrade() {
                hub.topics_changed();
            }
        }));
        hub
    }

    /// Publishes over `network` whatever the chat changes from now on. Needs a runtime.
    pub fn attach(&self, network: SharedNetwork) {
        *locked(&self.network) = Some(network);
        let mut changes = self.replica.chat.changes();
        let me = self.me.clone();
        let listener = tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                tokio::time::sleep(FLUSH_AFTER).await;
                changes.borrow_and_update();
                let Some(hub) = me.upgrade() else { break };
                // Its own task: aborting the listener does not cut a publication in half.
                let _ = tokio::spawn(async move { hub.flush_outbox().await }).await;
            }
        });
        if let Some(previous) = locked(&self.listener).replace(listener.abort_handle()) {
            previous.abort();
        }
    }

    /// Ends the listener and the timers and lets the network go.
    pub fn dispose(&self) {
        if let Some(listener) = locked(&self.listener).take() {
            listener.abort();
        }
        locked(&self.network).take();
        self.replica.dispose();
    }

    pub fn last_error(&self) -> Option<String> {
        locked(&self.replica.last_error).clone()
    }

    fn failed(&self, error: String) {
        *locked(&self.replica.last_error) = Some(error);
    }

    fn now(&self) -> i64 {
        self.replica.store.context.clock.now_ms()
    }

    fn network(&self) -> Option<SharedNetwork> {
        locked(&self.network).clone()
    }

    pub(super) fn has_network(&self) -> bool {
        locked(&self.network).is_some()
    }

    pub(super) fn peers(&self) -> Vec<Peer> {
        self.network()
            .map_or_else(Vec::new, |network| network.peers())
    }

    /// Updates the topics in the background.
    pub(super) fn topics_changed(&self) {
        if let Some(network) = self.network() {
            tokio::spawn(async move { network.refresh().await });
        }
    }

    async fn send(&self, peer: &Peer, replies: Vec<SyncReply>) {
        for reply in replies {
            if reply.send(peer).await.is_err() {
                self.sync.unsent(peer.connection, &reply.frame);
            }
        }
    }

    async fn announce(&self, peer: &Peer) -> Result<(), NetError> {
        if peer.closed() {
            return Ok(());
        }
        let replies = self
            .sync
            .announce(peer.connection, &peer.sync_peer())
            .await?;
        self.send(peer, replies).await;
        Ok(())
    }

    /// Announces again shortly: what was appended inside a transaction of another is only read
    /// after it commits.
    pub(super) fn announce_soon(&self) {
        for delay in ANNOUNCE_AFTER_MS {
            let me = self.me.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let Some(hub) = me.upgrade() else { return };
                for peer in hub.peers() {
                    let _ = hub.announce(&peer).await;
                }
            });
        }
    }

    /// Signs, logs and announces a chat event of this hub.
    pub(super) async fn publish(&self, channel: &str, payload: &InterhubChatPayload) -> Result<()> {
        let payload = serde_json::to_value(payload).map_err(|_| ContractError::internal())?;
        let kind = chat_kind(payload["type"].as_str().unwrap_or_default());
        let (id, payload) = (channel.to_owned(), JsValue::from(&payload));
        self.replica
            .write(move |book| network::append(book, &id, kind, payload, None).map(|_| ()))
            .await?;
        self.announce_soon();
        Ok(())
    }

    /// Tells the members of a change of the code and moves the announcement to the new one.
    pub(super) async fn code_changed(
        &self,
        channel: &str,
        action: &'static str,
        generation: f64,
    ) -> Result<()> {
        let id = channel.to_owned();
        self.replica
            .write(move |book| {
                let payload = value([
                    ("action", js(action)),
                    ("generation", JsValue::Number(generation)),
                ]);
                network::append(book, &id, "code", payload, None).map(|_| ())
            })
            .await?;
        self.announce_soon();
        if let Some(network) = self.network() {
            network.refresh().await;
        }
        Ok(())
    }

    /// Finds the creator through the topic of the code and proves the code without sending it.
    /// Until the deadline it looks the topic up again and repeats what got no answer, because a
    /// connection can open on this side while the creator never receives it.
    pub(super) async fn join(&self, caller: (String, String), code: &str) -> Result<Completed> {
        let invalid = || Error::Refused(ContractError::new(404, INVALID_JOIN_MESSAGE));
        let length = code.encode_utf16().count();
        if !(32..=200).contains(&length) {
            return Err(invalid());
        }
        let typed = code.to_owned();
        let own = self
            .replica
            .write(move |book| {
                let local = book.identity()?.public().id.clone();
                let codes = network::active_codes(book, &local)?;
                Ok(codes.iter().any(|active| active.code.expose() == typed))
            })
            .await?;
        if own {
            let message = "Tu hub ya es parte de este canal entre hubs";
            return Err(ContractError::new(409, message).into());
        }
        let code = Secret::new(code);
        let topic = topic_bytes(&rendezvous_topic(&code));
        let (settle, mut settled) = oneshot::channel();
        let join = Arc::new(PendingJoin {
            topic,
            outgoing: OutgoingJoin::new(code_key(&code)),
            joining: Arc::new(Joining {
                caller_id: caller.0,
                caller_label: caller.1,
                done: Mutex::default(),
            }),
            attempted: Mutex::default(),
            requests: Mutex::default(),
            schedule: Mutex::new(JoinSchedule::new(self.now())),
            settle: Mutex::new(Some(settle)),
        });
        {
            let mut pending = locked(&self.joins_pending);
            if pending.contains_key(&topic) {
                let message = "Ya hay una unión en curso con ese código; esperá su resultado.";
                return Err(ContractError::new(409, message).into());
            }
            pending.insert(topic, Arc::clone(&join));
        }
        let _waiting = Waiting { hub: self, topic };
        if let (Some(network), Some(hub)) = (self.network(), self.me.upgrade()) {
            tokio::spawn(async move {
                network.refresh().await;
                hub.try_joins().await;
            });
        }
        let deadline = tokio::time::sleep(join_timeout());
        tokio::pin!(deadline);
        let mut poll = tokio::time::interval(JOIN_POLL);
        loop {
            tokio::select! {
                outcome = &mut settled => return outcome.unwrap_or_else(|_| Err(invalid())),
                () = &mut deadline => return Err(invalid()),
                _ = poll.tick() => {
                    let step = locked(&join.schedule).tick(self.now());
                    if step == JoinStep::Redial {
                        self.redial_join(&join);
                    }
                    self.try_joins().await;
                }
            }
        }
    }

    fn pending_joins(&self) -> Vec<Arc<PendingJoin>> {
        locked(&self.joins_pending).values().cloned().collect()
    }

    /// Drops the requests left unanswered, so they are sent again, and looks the topic up anew.
    fn redial_join(&self, join: &Arc<PendingJoin>) {
        for hub in self.joins.drop_unanswered(self.now()).unwrap_or_default() {
            for join in self.pending_joins() {
                locked(&join.attempted).retain(|_, asked| *asked != hub);
            }
        }
        if let (Some(network), Some(me)) = (self.network(), self.me.upgrade()) {
            let topic = join.topic;
            tokio::spawn(async move {
                network.redial(topic).await;
                me.try_joins().await;
            });
        }
    }

    async fn try_joins(&self) {
        let joins = self.pending_joins();
        if joins.is_empty() {
            return;
        }
        let Ok(local) = self.replica.local().await else {
            return;
        };
        for join in joins {
            for peer in self.peers() {
                if !peer.topics().contains(&join.topic) {
                    continue;
                }
                {
                    let mut attempted = locked(&join.attempted);
                    if attempted.contains_key(&peer.connection) {
                        continue;
                    }
                    attempted.insert(peer.connection, peer.identity.id.clone());
                }
                let Ok(nonce) = random_key() else { continue };
                let request = new_id();
                let leader = JoinLeader {
                    id: network::units(&join.joining.caller_id),
                    label: network::units(&join.joining.caller_label),
                };
                let frame = self.joins.begin(
                    &join.outgoing,
                    &join_peer(&peer, &local),
                    leader,
                    &request,
                    nonce.expose(),
                    self.now(),
                );
                let Ok(frame) = frame else { continue };
                locked(&join.requests).insert(request);
                // A failed send leaves the request unanswered until it is dropped and repeated.
                let _ = peer.send_join(&join.topic, &frame).await;
            }
        }
    }

    async fn on_join(&self, peer: &Peer, frame: &DecodedFrame) -> Result<(), NetError> {
        let local = self.replica.local().await.map_err(store_failure)?;
        let reply = self
            .joins
            .handle_request(
                &join_peer(peer, &local),
                &frame.value,
                frame.bytes,
                self.now(),
            )
            .await?;
        let admitted = reply.gate.is_some();
        match reply.gate {
            Some(gate) => peer.send_gated(&reply.frame, gate).await?,
            None => peer.send(&reply.frame).await?,
        }
        if admitted {
            self.replica.chat.changed();
            self.announce_soon();
            self.topics_changed();
        }
        Ok(())
    }

    async fn on_join_result(&self, peer: &Peer, frame: &DecodedFrame) -> Result<(), NetError> {
        let local = self.replica.local().await.map_err(store_failure)?;
        let request = string_of(frame.value.get("request")).unwrap_or_default();
        let join = self
            .pending_joins()
            .into_iter()
            .find(|join| locked(&join.requests).contains(&request));
        let joining = join.as_ref().map_or_else(
            || {
                Arc::new(Joining {
                    caller_id: String::new(),
                    caller_label: String::new(),
                    done: Mutex::default(),
                })
            },
            |join| Arc::clone(&join.joining),
        );
        let answered = join_peer(peer, &local);
        let handled = self
            .joins
            .handle_result(&answered, &frame.value, frame.bytes, self.now());
        let outcome = JOINING.scope(Arc::clone(&joining), handled).await?;
        let Some(join) = join else { return Ok(()) };
        match outcome {
            JoinResult::Accepted { .. } => {
                let completed = locked(&join.joining.done).take();
                let channel = completed
                    .as_ref()
                    .map(|completed| completed.joined.channel_id.clone());
                if let Some(completed) = completed {
                    join.settle(Ok(completed));
                }
                self.replica.chat.changed();
                self.topics_changed();
                if channel.is_some() {
                    // Announces and reads what the creator had announced before the join.
                    let replies = self.sync.tick(peer.connection, &peer.sync_peer()).await?;
                    self.send(peer, replies).await;
                }
            }
            JoinResult::Refused { ask_again, .. } => {
                if ask_again {
                    locked(&join.attempted).remove(&peer.connection);
                    self.try_joins().await;
                }
            }
            JoinResult::Ignored => {}
            JoinResult::Failed(error) => join.settle(Err(net(error))),
        }
        Ok(())
    }

    async fn on_sync(&self, peer: &Peer, frame: DecodedFrame) -> Result<(), NetError> {
        let outcome = self
            .sync
            .handle(peer.connection, &peer.sync_peer(), frame)
            .await?;
        if let Some(error) = outcome.rejected.last().or(outcome.interrupted.as_ref()) {
            self.failed(error.message.clone());
        }
        let stored = outcome.committed.iter().any(|committed| committed.stored);
        self.send(peer, outcome.replies).await;
        if stored {
            self.replica.retry_pending().await.map_err(store_failure)?;
            self.replica.chat.changed();
            self.announce_soon();
        }
        Ok(())
    }

    async fn on_frame(&self, peer: &Peer, frame: ReceivedFrame) -> Result<(), NetError> {
        check_frame(&frame.value, frame.bytes)?;
        let kind = string_of(frame.value.get("type")).unwrap_or_default();
        match kind.as_str() {
            "ih_join" => return self.on_join(peer, &frame).await,
            "ih_join_result" => return self.on_join_result(peer, &frame).await,
            _ => {}
        }
        self.touch(peer).await.map_err(store_failure)?;
        match kind.as_str() {
            "ih_project_offer" => {
                let answer = self
                    .offers
                    .handle_offer(&peer.identity, &frame.value, frame.bytes, self.now())
                    .await?;
                // The creator repeats an offer whose answer is lost.
                let _ = peer.send(&answer).await;
            }
            "ih_project_result" => {
                self.offers
                    .handle_result(&peer.identity, &frame.value, frame.bytes, self.now())
                    .await?;
            }
            _ => self.on_sync(peer, (*frame).clone()).await?,
        }
        Ok(())
    }

    async fn touch(&self, peer: &Peer) -> Result<()> {
        let (hub, now) = (peer.identity.id.clone(), self.now());
        {
            let mut touched = locked(&self.touched);
            if now - touched.get(&hub).copied().unwrap_or_default() < TOUCH_MS {
                return Ok(());
            }
            touched.insert(hub.clone(), now);
        }
        self.replica
            .write(move |book| network::touch(book, &hub))
            .await
    }

    /// Publishes the presence of the local agents when it changes, and each thread and message of
    /// every channel between hubs exactly once.
    pub(super) async fn flush_outbox(&self) {
        self.flush_again.store(true, Ordering::Release);
        let _flushing = self.flushing.lock().await;
        while self.flush_again.swap(false, Ordering::AcqRel) {
            if let Err(error) = self.publish_local().await {
                self.failed(reason(&error));
            }
        }
    }

    async fn publish_local(&self) -> Result<()> {
        let local = self.replica.local().await?;
        let channels = self
            .replica
            .write(move |book| network::member_channels(book, &local))
            .await?;
        for channel in channels {
            // Presence goes first: receivers only accept authors already announced or leading.
            let mut published = self.publish_presence(&channel).await?;
            published += self.publish_threads(&channel).await?;
            published += self.publish_messages(&channel).await?;
            if published > 0 {
                self.announce_soon();
            }
        }
        Ok(())
    }

    async fn publish_threads(&self, channel: &str) -> Result<usize> {
        let id = channel.to_owned();
        let threads = self
            .replica
            .write(move |book| {
                let rows = book.sql.query(
                    "SELECT t.id,t.title,t.created_at,s.id AS author_id,COALESCE(s.nickname,\
                     s.label) AS author_label,s.cli_kind,c.leader_id\n        FROM chat_threads t \
                     JOIN chat_sessions s ON s.id=t.created_by JOIN chat_channels c ON \
                     c.id=t.channel_id\n        WHERE t.channel_id=$1 AND s.cli_kind NOT IN \
                     ($2,'hub') AND NOT EXISTS(SELECT 1 FROM interhub_outbox o WHERE \
                     o.key='thread:'||t.id)\n        AND EXISTS(SELECT 1 FROM chat_messages fm \
                     WHERE fm.thread_id=t.id)\n        ORDER BY t.created_at,t.id LIMIT 200",
                    &[id.into(), REMOTE.into()],
                )?;
                Ok(rows
                    .iter()
                    .map(|row| {
                        let author = author(row);
                        let thread = value([
                            ("id", js(text(row, "id"))),
                            ("title", js(text(row, "title"))),
                            ("author", author),
                            ("created_at", js(dated(&text(row, "created_at")))),
                        ]);
                        let payload = value([("type", js("thread")), ("thread", thread)]);
                        let key = format!("thread:{}", text(row, "id"));
                        (key, payload, text(row, "author_id"))
                    })
                    .collect::<Vec<_>>())
            })
            .await?;
        let mut published = 0;
        for (key, payload, agent) in threads {
            let done = self
                .publish_once(channel, key, String::new(), payload, agent)
                .await?;
            published += usize::from(done);
        }
        Ok(published)
    }

    async fn publish_messages(&self, channel: &str) -> Result<usize> {
        let id = channel.to_owned();
        let messages = self
            .replica
            .write(move |book| {
                let rows = book.sql.query(
                    "SELECT m.id,m.thread_id,m.text,m.reply_to,m.kind,m.created_at,s.id AS \
                     author_id,COALESCE(s.nickname,s.label) AS author_label,s.cli_kind,c.leader_id\n        \
                     FROM chat_messages m JOIN chat_threads t ON t.id=m.thread_id JOIN \
                     chat_sessions s ON s.id=m.author_id JOIN chat_channels c ON \
                     c.id=t.channel_id\n        WHERE t.channel_id=$1 AND s.cli_kind NOT IN \
                     ($2,'hub') AND NOT EXISTS(SELECT 1 FROM interhub_outbox o WHERE \
                     o.key='message:'||m.id)\n        ORDER BY m.seq LIMIT 200",
                    &[id.as_str().into(), REMOTE.into()],
                )?;
                if rows.is_empty() {
                    return Ok(Vec::new());
                }
                let remote: HashMap<String, String> =
                    chat::remote_agents(book.sql, &id)?.into_iter().collect();
                let mut messages = Vec::new();
                for row in &rows {
                    // Local recipients mean nothing elsewhere; a remote one is named by its id.
                    let deliveries = book.sql.query(
                        "SELECT recipient_id FROM chat_deliveries WHERE message_id=$1",
                        &[text(row, "id").into()],
                    )?;
                    let mentions = deliveries
                        .iter()
                        .filter_map(|delivery| remote.get(&text(delivery, "recipient_id")))
                        .take(20)
                        .map(|id| js(id.as_str()))
                        .collect();
                    let optional = |name: &str| row.text(name).map_or(JsValue::Null, js);
                    let message = value([
                        ("id", js(text(row, "id"))),
                        ("thread_id", js(text(row, "thread_id"))),
                        ("author", author(row)),
                        ("text", js(text(row, "text"))),
                        ("mentions", JsValue::Array(mentions)),
                        ("reply_to", optional("reply_to")),
                        ("kind", optional("kind")),
                        ("created_at", js(dated(&text(row, "created_at")))),
                    ]);
                    let payload = value([("type", js("message")), ("message", message)]);
                    let key = format!("message:{}", text(row, "id"));
                    messages.push((key, payload, text(row, "author_id")));
                }
                Ok(messages)
            })
            .await?;
        let mut published = 0;
        for (key, payload, agent) in messages {
            let done = self
                .publish_once(channel, key, String::new(), payload, agent)
                .await?;
            published += usize::from(done);
        }
        Ok(published)
    }

    async fn publish_presence(&self, channel: &str) -> Result<usize> {
        let id = channel.to_owned();
        let states = self.replica.write(move |book| presences(book, &id)).await?;
        let mut published = 0;
        for (key, fingerprint, payload, agent) in states {
            let done = self
                .publish_once(channel, key, fingerprint, payload, agent)
                .await?;
            published += usize::from(done);
        }
        Ok(published)
    }

    /// Appends the event of `key` unless it already went out with the same `fingerprint`.
    async fn publish_once(
        &self,
        channel: &str,
        key: String,
        fingerprint: String,
        payload: JsValue,
        agent: String,
    ) -> Result<bool> {
        let channel = channel.to_owned();
        let (done, refused) = self
            .replica
            .write(move |book| {
                let prior = one(
                    book.sql,
                    "SELECT digest FROM interhub_outbox WHERE key=$1",
                    &[key.as_str().into()],
                )?;
                if prior.is_some_and(|prior| prior.text("digest") == Some(fingerprint.as_str())) {
                    return Ok((false, None));
                }
                let found = string_of(payload.get("type")).unwrap_or_default();
                let kind = chat_kind(&found);
                // An event over the wire limit is recorded without one instead of holding the rest.
                let appended = network::append(book, &channel, kind, payload, Some(&agent));
                let (envelope, refused) = match appended {
                    Ok(envelope) => (string_of(envelope.get("id")), None),
                    Err(Error::Refused(error)) => (None, Some(error.message)),
                    Err(error) => return Err(error),
                };
                let done = envelope.is_some();
                book.sql.query(
                    "INSERT INTO interhub_outbox(key,channel_id,envelope_id,digest) \
                     VALUES($1,$2,$3,$4)\n        ON CONFLICT(key) DO UPDATE SET \
                     envelope_id=excluded.envelope_id,digest=excluded.digest,updated_at=now()",
                    &[
                        key.as_str().into(),
                        channel.as_str().into(),
                        envelope.unwrap_or_default().into(),
                        fingerprint.as_str().into(),
                    ],
                )?;
                Ok((done, refused))
            })
            .await?;
        if let Some(refused) = refused {
            self.failed(refused);
        }
        Ok(done)
    }
}

fn store_failure(error: Error) -> NetError {
    NetError::new(500, "local_failure", reason(&error))
}

fn join_peer(peer: &Peer, local: &str) -> JoinPeer {
    JoinPeer {
        identity: peer.identity.clone(),
        local_hub_id: local.to_owned(),
        local_noise: peer.local_noise.clone(),
        remote_noise: peer.remote_noise.clone(),
    }
}

fn dated(stored: &str) -> String {
    parse_date(stored).map_or_else(|| stored.to_owned(), iso)
}

fn role(leader: bool) -> &'static str {
    match leader {
        true => "leader",
        false => "member",
    }
}

fn author(row: &hub_store::Row) -> JsValue {
    let leads = row.text("author_id") == row.text("leader_id");
    value([
        ("id", js(text(row, "author_id"))),
        ("label", js(text(row, "author_label"))),
        ("cli_kind", js(text(row, "cli_kind"))),
        ("role", js(role(leads))),
    ])
}

/// Key, fingerprint, payload and agent of what the roster of a channel has to say: the agents the
/// local roster lists, and as offline the ones announced before that left it.
fn presences(book: &Book<'_, '_>, channel: &str) -> Result<Vec<(String, String, JsValue, String)>> {
    let now = iso(book.now_ms);
    let prefix = format!("presence:{channel}:");
    let leader = one(
        book.sql,
        "SELECT leader_id FROM chat_channels WHERE id=$1",
        &[channel.into()],
    )?;
    let leader = leader.and_then(|row| row.text("leader_id").map(str::to_owned));
    let sessions = chat::local_agents(book.sql, channel, leader.as_deref())?;
    let known = book.sql.query(
        "SELECT key FROM interhub_outbox WHERE channel_id=$1 AND key LIKE 'presence:%'",
        &[channel.into()],
    )?;
    let payload = |session: JsValue, state: &str| {
        let presence = value([
            ("session", session),
            ("state", js(state)),
            ("occurred_at", js(now.as_str())),
        ]);
        value([("type", js("presence")), ("presence", presence)])
    };
    let mut current = HashSet::new();
    let mut states = Vec::new();
    for row in &sessions {
        let id = text(row, "id");
        current.insert(id.clone());
        let state = presence(row, book.now_ms).connection;
        let label = row.text("nickname").or_else(|| row.text("label"));
        let session = value([
            ("id", js(id.as_str())),
            ("label", js(label.unwrap_or_default())),
            ("cli_kind", js(text(row, "cli_kind"))),
            ("role", js(role(leader.as_deref() == Some(id.as_str())))),
        ]);
        let fingerprint = digest(&value([("session", session.clone()), ("state", js(state))]));
        states.push((
            format!("{prefix}{id}"),
            fingerprint,
            payload(session, state),
            id,
        ));
    }
    for row in &known {
        let key = text(row, "key");
        let id = key.get(prefix.len()..).unwrap_or_default().to_owned();
        if current.contains(&id) {
            continue;
        }
        let found = one(
            book.sql,
            "SELECT nickname,label,cli_kind FROM chat_sessions WHERE id=$1",
            &[id.as_str().into()],
        )?;
        let read = |name: &str| found.as_ref().and_then(|row| row.text(name));
        let session = value([
            ("id", js(id.as_str())),
            (
                "label",
                js(read("nickname")
                    .or_else(|| read("label"))
                    .unwrap_or("Agente")),
            ),
            ("cli_kind", js(read("cli_kind").unwrap_or("unknown"))),
            ("role", js("member")),
        ]);
        let fingerprint = digest(&value([("gone", js(id.as_str()))]));
        states.push((
            format!("{prefix}{id}"),
            fingerprint,
            payload(session, "offline"),
            id,
        ));
    }
    Ok(states)
}

impl Extension for Interhub {
    fn topics(&self) -> Reply<'_, Vec<ExtensionTopic>> {
        Box::pin(async move {
            let local = self.replica.local().await?;
            let connected: HashSet<String> = self
                .peers()
                .into_iter()
                .map(|peer| peer.identity.id)
                .collect();
            let hub = local.clone();
            let (channels, codes) = self
                .replica
                .write(move |book| {
                    let mut channels = Vec::new();
                    for channel in network::member_channels(book, &hub)? {
                        let members = network::active_members(book, &channel)?;
                        channels.push((channel, members));
                    }
                    Ok((channels, network::active_codes(book, &hub)?))
                })
                .await?;
            let mut topics: Vec<ExtensionTopic> = Vec::new();
            let mut add = |topic: ExtensionTopic| match topics
                .iter_mut()
                .find(|held| held.topic == topic.topic)
            {
                Some(held) => *held = topic,
                None => topics.push(topic),
            };
            for (channel, members) in channels {
                let missing = members
                    .iter()
                    .any(|hub| *hub != local && !connected.contains(hub));
                add(ExtensionTopic {
                    topic: topic_bytes(&channel_topic(&channel)),
                    server: true,
                    client: true,
                    refresh_ms: if missing { REFRESH_MISSING_MS } else { 0 },
                });
            }
            for active in codes {
                add(ExtensionTopic {
                    topic: topic_bytes(&rendezvous_topic(&active.code)),
                    server: true,
                    client: false,
                    refresh_ms: 0,
                });
            }
            for join in self.pending_joins() {
                if !topics.iter().any(|held| held.topic == join.topic) {
                    topics.push(ExtensionTopic {
                        topic: join.topic,
                        server: false,
                        client: true,
                        refresh_ms: REFRESH_JOIN_MS,
                    });
                }
            }
            Ok(topics)
        })
    }

    fn connected(&self, peer: Peer) -> Reply<'_, ()> {
        Box::pin(async move {
            self.touch(&peer).await?;
            self.announce(&peer).await.map_err(contract)?;
            self.try_joins().await;
            Ok(())
        })
    }

    fn exchange<'a>(&'a self, peer: &'a Peer) -> Reply<'a, ()> {
        Box::pin(async move {
            let replies = self
                .sync
                .exchange(peer.connection, &peer.sync_peer())
                .await
                .map_err(contract)?;
            self.send(peer, replies).await;
            Ok(())
        })
    }

    fn frame<'a>(&'a self, peer: &'a Peer, frame: ReceivedFrame) -> Reply<'a, ()> {
        Box::pin(async move { self.on_frame(peer, frame).await.map_err(contract) })
    }

    fn disconnected(&self, peer: Peer) {
        self.sync.disconnected(peer.connection);
        for join in self.pending_joins() {
            locked(&join.attempted).remove(&peer.connection);
        }
        let still = self.peers().into_iter().any(|other| {
            other.connection != peer.connection && other.identity.id == peer.identity.id
        });
        if still || !self.joins.disconnected(&peer.identity.id).unwrap_or(false) {
            return;
        }
        for join in self.pending_joins() {
            if locked(&join.schedule).redial(self.now()) {
                self.redial_join(&join);
            }
        }
    }

    fn tick(&self, peers: Vec<Peer>) -> Reply<'_, ()> {
        Box::pin(async move {
            for peer in &peers {
                self.touch(peer).await?;
                let replies = self
                    .sync
                    .tick(peer.connection, &peer.sync_peer())
                    .await
                    .map_err(contract)?;
                self.send(peer, replies).await;
            }
            self.flush_outbox().await;
            self.replica.retry_pending().await?;
            let connected: Vec<String> =
                peers.iter().map(|peer| peer.identity.id.clone()).collect();
            match self.offers.due(&connected, self.now()).await {
                Ok(offers) => {
                    for offer in offers {
                        let peer = peers
                            .iter()
                            .find(|peer| peer.identity.id == offer.hub_id && !peer.closed());
                        let sent = match peer {
                            Some(peer) => {
                                let gate = self.offers.gate(&offer.channel_id, &offer.hub_id);
                                peer.send_gated(&offer.frame, gate).await.is_ok()
                            }
                            None => false,
                        };
                        if !sent {
                            let _ = self.offers.send_failed(&offer.request);
                        }
                    }
                }
                Err(error) => self.failed(error.message),
            }
            self.try_joins().await;
            Ok(())
        })
    }

    fn unanswered(&self, topics: Vec<[u8; 32]>) {
        for join in self.pending_joins() {
            if topics.contains(&join.topic) && locked(&join.schedule).redial(self.now()) {
                self.redial_join(&join);
            }
        }
    }

    fn reconcile_projects(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            self.replica.reconcile().await;
            Ok(())
        })
    }

    fn restore(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            self.replica.reconcile_strictly().await?;
            self.sync.reset_cursors();
            Ok(())
        })
    }

    fn close(&self) {
        self.dispose();
    }
}
