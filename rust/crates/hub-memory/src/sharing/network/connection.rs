//! One connection: the `hello`, then the offers, pulls and pages of the shared projects.
//!
//! A single task reads and answers its frames in order; the offers and exchanges the network asks
//! for reach it as commands, so nothing of the protocol runs twice at once.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::JsValue;
use hub_net::{
    ExchangePort, NetError, NetFuture, PeerSession, Position, PositionRow, ReceivedFrame,
    SwarmConnection, authenticate_connection, digest, missing, positions, positions_schema,
    positions_value,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::{Inner, Peer};
use crate::cancel::Cancel;
use crate::data::{js, object, string as string_of, to_text, truthy};
use crate::error::{Error, Result};
use crate::sharing::policy::{active, field, items, member, role, text_of};
use crate::sharing::projects::{Book, Imported, Project, net};
use crate::sharing::publications::{apply_pending, in_transaction};
use crate::sql::{one, text};

/// How long a peer has to answer a `positions_request`.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
/// Marks a failure of this hub while it was answering a `positions_request`.
const LOCAL_FAILURE: &str = "local_failure";

/// Requests of the network to the task of a connection.
pub(super) enum Command {
    Offer(oneshot::Sender<()>),
    Exchange(oneshot::Sender<Result<()>>),
}

/// How far a peer read one project.
#[derive(Clone, Copy, Default)]
pub(super) struct Transfer {
    /// The cursor the peer confirmed by asking for what follows it.
    pub acknowledged: i64,
    served: i64,
    pub pulling: bool,
}

/// What the network reads of a connection.
#[derive(Default)]
pub(super) struct Shared {
    /// Set once the `hello` of the peer was verified.
    pub peer: Option<Peer>,
    pub projects: Vec<String>,
    pub transfers: BTreeMap<String, Transfer>,
}

pub(super) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What this connection told and heard about each project.
#[derive(Default)]
struct Talk {
    /// The revision of each project last offered.
    offered: BTreeMap<String, String>,
    cursors: BTreeMap<String, i64>,
    requested: BTreeSet<String>,
    /// Projects whose positions were already compared since the last exchange.
    exchanged: BTreeSet<String>,
}

struct Link {
    inner: Arc<Inner>,
    peer: Peer,
    projects: Vec<String>,
    shared: Arc<Mutex<Shared>>,
    talk: Mutex<Talk>,
}

/// Where a `positions_request` waits for its `positions_sent`.
struct Awaited {
    done: oneshot::Sender<Result<()>>,
    until: Instant,
}

fn invalid_frame() -> Error {
    ContractError::new(422, "Mensaje P2P desconocido").into()
}

/// A failure that is not a refusal of the protocol: its text stays here.
fn unexplained() -> Error {
    Error::Store(hub_store::Error::rejected("invalid_frame"))
}

fn closing(error: &Error) -> String {
    match error {
        Error::Refused(error) => format!("Conexión cerrada: {}", error.message),
        Error::Store(_) => {
            "Un peer envió datos inválidos o perdió acceso; conexión cerrada".to_owned()
        }
    }
}

fn frame_text(frame: &JsValue, key: &str) -> String {
    frame
        .get(key)
        .map_or_else(|| "undefined".to_owned(), to_text)
}

/// `Number.isSafeInteger`.
#[allow(clippy::cast_possible_truncation)]
fn safe_integer(value: Option<&JsValue>) -> Option<i64> {
    match value {
        Some(JsValue::Number(number))
            if number.fract() == 0.0 && number.abs() <= MAX_SAFE_INTEGER =>
        {
            Some(*number as i64)
        }
        _ => None,
    }
}

#[allow(clippy::cast_precision_loss)]
fn number(value: i64) -> JsValue {
    JsValue::Number(value as f64)
}

/// A project of this hub that `remote` announced and is a member of, in any state.
fn allowed(book: &Book<'_, '_>, id: &str, remote: &str, announced: &[String]) -> Result<Project> {
    let listed = announced.iter().any(|project| project == id);
    check(listed, "Proyecto no anunciado", 403)?;
    let project = book.get(id)?;
    check(project.enabled, "Proyecto pausado", 403)?;
    let known = member(&project.policy, remote).is_some();
    check(known, "Peer sin acceso vigente", 403)?;
    Ok(project)
}

fn position_rows(book: &Book<'_, '_>, project: &str) -> Result<Vec<Position>> {
    let rows = book.sql.query(
        "SELECT id,document->>'author' AS signer,document->>'origin_seq' AS origin_seq FROM \
         shared_events WHERE project_id=$1 ORDER BY signer,id",
        &[project.into()],
    )?;
    let rows = rows.iter().map(|row| PositionRow {
        id: text(row, "id"),
        signer: text(row, "signer"),
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        origin_seq: row
            .number("origin_seq")
            .filter(|seq| seq.fract() == 0.0 && *seq > 0.0 && *seq <= MAX_SAFE_INTEGER)
            .map(|seq| seq as u64),
    });
    Ok(positions(rows.collect()))
}

/// The sequence this hub voided right after `after`, to tell a peer that asks from there.
fn voided(book: &Book<'_, '_>, after: i64) -> Result<Option<JsValue>> {
    let row = one(
        book.sql,
        "SELECT seq FROM p2p_voided WHERE kind=$1 AND seq=$2",
        &[
            "shared_events".into(),
            hub_store::Param::Integer(after.saturating_add(1)),
        ],
    )?;
    Ok(row.and_then(|row| row.number("seq")).map(JsValue::Number))
}

impl Link {
    fn remote(&self) -> &str {
        &self.peer.identity.id
    }

    async fn send(&self, frame: Vec<(&'static str, JsValue)>) -> Result<()> {
        let entry = |(key, value): (&str, JsValue)| (key.into(), value);
        let frame = JsValue::Object(frame.into_iter().map(entry).collect());
        self.peer.sender.send(&frame).await.map_err(net)
    }

    /// Offers every project both hubs hold whose policy or log moved since the last offer.
    async fn offer(&self) -> Result<()> {
        for id in self.inner.joined() {
            if !self.projects.contains(&id) {
                continue;
            }
            let (project_id, remote) = (id.clone(), self.remote().to_owned());
            let announced = self.projects.clone();
            let found = in_transaction(&self.inner.store, move |book| {
                let project = allowed(book, &project_id, &remote, &announced)?;
                let who = book.identity()?.public().id.clone();
                let me = member(&project.policy, &who);
                let owner = active(me, book.now_ms) && me.is_some_and(|me| role(me) == "owner");
                let both = active(me, book.now_ms)
                    && active(member(&project.policy, &remote), book.now_ms);
                let clean = project.conflict.as_deref().is_none_or(str::is_empty);
                Ok((owner, both && clean))
            })
            .await;
            let Ok((owner, comparable)) = found else {
                continue;
            };
            if owner {
                let (project_id, remote) = (id.clone(), self.remote().to_owned());
                // A renewal that cannot be made does not stop the offer.
                let _ = in_transaction(&self.inner.store, move |book| {
                    book.renew(&project_id, &remote)
                })
                .await;
            }
            let project_id = id.clone();
            let (packet, last) = in_transaction(&self.inner.store, move |book| {
                let packet = book.invitation(&project_id)?;
                let row = one(
                    book.sql,
                    "SELECT COALESCE(max(seq),0) AS seq FROM shared_events WHERE project_id=$1",
                    &[project_id.as_str().into()],
                )?;
                let last = row.and_then(|row| row.number("seq")).unwrap_or_default();
                Ok((packet, JsValue::Number(last)))
            })
            .await?;
            let policy = items(&packet, "policies").last().cloned();
            let revision = digest(&object([
                ("last", policy.unwrap_or(JsValue::Null)),
                ("seq", last.clone()),
            ]));
            {
                let mut talk = locked(&self.talk);
                if talk.offered.get(&id) == Some(&revision) {
                    continue;
                }
                talk.offered.insert(id.clone(), revision);
            }
            locked(&self.shared)
                .transfers
                .entry(id.clone())
                .or_default();
            let mut frame = vec![("type", js("offer")), ("packet", packet), ("last", last)];
            // Read only for an offer that is sent: it walks every contribution of the project.
            if self.peer.positions && comparable {
                let told = in_transaction(&self.inner.store, move |book| position_rows(book, &id));
                frame.push(("positions", positions_value(&told.await?)));
            }
            self.send(frame).await?;
        }
        Ok(())
    }

    /// The project while both hubs have current access to it and its administration is whole.
    async fn data_access(&self, id: &str) -> Result<Option<Project>> {
        let (project_id, remote) = (id.to_owned(), self.remote().to_owned());
        let announced = self.projects.clone();
        let (project, open) = in_transaction(&self.inner.store, move |book| {
            let project = allowed(book, &project_id, &remote, &announced)?;
            let who = book.identity()?.public().id.clone();
            let open = project.conflict.as_deref().is_none_or(str::is_empty)
                && active(member(&project.policy, &remote), book.now_ms)
                && active(member(&project.policy, &who), book.now_ms);
            Ok((project, open))
        })
        .await?;
        if open {
            return Ok(Some(project));
        }
        locked(&self.talk).requested.remove(id);
        // The connection stays for the policy: destroying it would drop the revocation queued
        // behind a pull in flight.
        self.offer().await?;
        Ok(None)
    }

    async fn on_offer(&self, frame: &JsValue) -> Result<()> {
        let packet = frame.get("packet").cloned().unwrap_or(JsValue::Null);
        let genesis = packet.get("genesis").and_then(|genesis| genesis.get("id"));
        let id = genesis.map_or_else(|| "undefined".to_owned(), to_text);
        // Who may not be a member yet in our copy: the signed chain establishes it first.
        let listed = self.inner.joined().contains(&id) && self.projects.contains(&id);
        check(listed, "Proyecto no anunciado", 403)?;
        let imported = in_transaction(&self.inner.store, move |book| book.import(&packet, false));
        let imported = imported.await?;
        let applied = matches!(imported, Imported::Applied { .. });
        imported.answer()?;
        if applied && let Some(extension) = &self.inner.extension {
            extension.reconcile_projects().await?;
        }
        if self.data_access(&id).await?.is_none() {
            return Ok(());
        }
        self.offer().await?;
        let told = frame.get("positions");
        if self.peer.positions && truthy(told) && !locked(&self.talk).exchanged.contains(&id) {
            let told = told.cloned().unwrap_or(JsValue::Null);
            positions_schema()
                .parse(Some(&told.to_serde()))
                .map_err(ContractError::from)?;
            locked(&self.talk).exchanged.insert(id.clone());
            let project_id = id.clone();
            let local = in_transaction(&self.inner.store, move |book| {
                position_rows(book, &project_id)
            })
            .await?;
            let remote = match &told {
                JsValue::Array(remote) => remote.as_slice(),
                _ => &[],
            };
            let remote: Vec<(String, String)> = remote
                .iter()
                .map(|position| (text_of(position, "signer"), text_of(position, "hash")))
                .collect();
            let remote = remote
                .iter()
                .map(|(signer, hash)| (signer.as_str(), hash.as_str()));
            if missing(&local, remote) {
                locked(&self.talk).cursors.remove(&id);
            }
        }
        let after = {
            let mut talk = locked(&self.talk);
            let cursor = talk.cursors.get(&id).copied();
            let ahead = match (cursor, frame.get("last")) {
                (None, _) => true,
                #[allow(clippy::cast_precision_loss)]
                (Some(cursor), Some(JsValue::Number(last))) => *last > cursor as f64,
                _ => false,
            };
            (ahead && talk.requested.insert(id.clone())).then(|| cursor.unwrap_or_default())
        };
        if let Some(after) = after {
            let frame = vec![("type", js("pull")), ("project", js(id))];
            self.send([frame, vec![("after", number(after))]].concat())
                .await?;
        }
        Ok(())
    }

    async fn on_pull(&self, frame: &JsValue) -> Result<()> {
        let project = frame_text(frame, "project");
        let Some(state) = self.data_access(&project).await? else {
            return Ok(());
        };
        let after = safe_integer(frame.get("after")).filter(|after| *after >= 0);
        let Some(after) = after else {
            return Err(ContractError::new(422, "Cursor inválido").into());
        };
        let mut transfer = locked(&self.shared)
            .transfers
            .get(&project)
            .copied()
            .unwrap_or_default();
        // The next pull is what confirms the page before it: writing it is not receiving it.
        check(after <= transfer.served, "Cursor no enviado", 422)?;
        transfer.acknowledged = after;
        transfer.pulling = true;
        locked(&self.shared)
            .transfers
            .insert(project.clone(), transfer);
        let (project_id, sequenced) = (project.clone(), self.peer.positions);
        // One event at a time: it may carry an attachment of 25 MB.
        let (rows, voided) = in_transaction(&self.inner.store, move |book| {
            let rows = book.events(&project_id, after, 1)?;
            let voided = match sequenced {
                true => voided(book, after)?,
                false => None,
            };
            Ok((rows, voided))
        })
        .await?;
        let served = rows.last().map_or(after, |row| row.seq);
        if let Some(transfer) = locked(&self.shared).transfers.get_mut(&project) {
            transfer.served = served;
        }
        // What was contributed offline and later revoked without a checkpoint is skipped, so that
        // no connection stops at that cursor.
        let now = self.inner.store.context.clock.now_ms();
        let checkpointed = items(&state.policy, "history");
        let rows = rows.into_iter().filter(|row| {
            let author = member(&state.policy, &text_of(&row.document, "author"));
            let id = field(&row.document, "id");
            checkpointed.contains(id)
                || (active(author, now)
                    && (author.is_some_and(|author| role(author) != "reader")
                        || string_of(row.payload.get("kind")).as_deref() == Some("receipt")))
        });
        let rows = rows.map(|row| object([("seq", number(row.seq)), ("document", row.document)]));
        let mut page = vec![
            ("type", js("page")),
            ("project", js(project)),
            ("cursor", number(served)),
        ];
        if let Some(voided) = voided {
            page.push(("voided", voided));
        }
        page.push(("rows", JsValue::Array(rows.collect())));
        self.send(page).await
    }

    async fn on_page(&self, frame: &JsValue) -> Result<()> {
        let project = frame_text(frame, "project");
        if self.data_access(&project).await?.is_none() {
            return Ok(());
        }
        let (requested, before) = {
            let talk = locked(&self.talk);
            let before = talk.cursors.get(&project).copied().unwrap_or_default();
            (talk.requested.contains(&project), before)
        };
        let rows = match frame.get("rows") {
            Some(JsValue::Array(rows)) if requested && rows.len() <= 1 => rows,
            _ => return Err(ContractError::new(422, "Página no solicitada").into()),
        };
        let cursor = safe_integer(frame.get("cursor")).filter(|cursor| *cursor >= before);
        let Some(cursor) = cursor else {
            return Err(ContractError::new(422, "Cursor inválido").into());
        };
        for row in rows {
            let seq = safe_integer(row.get("seq"));
            let document = row.get("document");
            let of = document.and_then(|document| string_of(document.get("project")));
            let valid = seq.is_some_and(|seq| seq > before && seq <= cursor)
                && of.as_deref() == Some(project.as_str());
            check(valid, "Página inválida", 422)?;
            let document = document.cloned().unwrap_or(JsValue::Null);
            self.receive_event(document).await?;
        }
        locked(&self.talk).cursors.insert(project.clone(), cursor);
        if cursor > before {
            let frame = vec![("type", js("pull")), ("project", js(project))];
            self.send([frame, vec![("after", number(cursor))]].concat())
                .await
        } else {
            locked(&self.talk).requested.remove(&project);
            apply_pending(&self.inner.store).await.map(|_| ())
        }
    }

    async fn receive_event(&self, document: JsValue) -> Result<()> {
        let via = self.remote().to_owned();
        let hint = in_transaction(&self.inner.store, move |book| {
            if !book.receive(&document, &via, None)? {
                return Ok(None);
            }
            let row = one(
                book.sql,
                "SELECT payload->>'message' AS message FROM shared_events WHERE id=$1 AND \
                 payload->>'kind'='receipt'",
                &[text_of(&document, "id").into()],
            )?;
            Ok(row.and_then(|row| row.text("message").map(str::to_owned)))
        })
        .await?;
        if let Some(message) = hint {
            self.inner.receipt(&message);
        }
        Ok(())
    }

    async fn receive(&self, session: &PeerSession, frame: ReceivedFrame) -> Result<()> {
        let kind = string_of(frame.value.get("type"));
        let kind = kind.as_deref();
        if self.peer.positions && kind == Some("positions_request") {
            return session
                .answer_positions_request(&frame.value, self)
                .await
                .map_err(|error| match error.code == LOCAL_FAILURE {
                    true => unexplained(),
                    false => net(error),
                });
        }
        if kind.is_some_and(|kind| kind.starts_with("ih_")) {
            let Some(extension) = &self.inner.extension else {
                return Err(invalid_frame());
            };
            return Ok(extension.frame(&self.peer, frame).await?);
        }
        match kind {
            Some("offer") => self.on_offer(&frame.value).await,
            Some("pull") => self.on_pull(&frame.value).await,
            Some("page") => self.on_page(&frame.value).await,
            _ => Err(unexplained()),
        }
    }

    /// Offers and announces everything again, then asks the peer to do the same.
    async fn exchange(
        &self,
        awaited: &mut BTreeMap<String, Awaited>,
        done: oneshot::Sender<Result<()>>,
    ) {
        {
            let mut talk = locked(&self.talk);
            talk.exchanged.clear();
            talk.offered.clear();
        }
        let request = uuid::Uuid::new_v4().to_string();
        let sent = async {
            self.offer().await?;
            if let Some(extension) = &self.inner.extension {
                extension.exchange(&self.peer).await?;
            }
            let frame = vec![("type", js("positions_request"))];
            self.send([frame, vec![("request", js(request.as_str()))]].concat())
                .await
        };
        match sent.await {
            // The time to answer counts from the request, not from the offers before it.
            Ok(()) => {
                let until = Instant::now() + ANSWER_TIMEOUT;
                awaited.insert(request, Awaited { done, until });
            }
            Err(error) => {
                let _ = done.send(Err(error));
            }
        }
    }

    /// The `positions_sent` of a request of ours.
    fn answered(&self, awaited: &mut BTreeMap<String, Awaited>, frame: &JsValue) -> Result<()> {
        let request = string_of(frame.get("request"))
            .filter(|request| uuid::Uuid::try_parse(request).is_ok() && request.len() == 36);
        let Some(request) = request else {
            return Err(invalid_frame());
        };
        if let Some(waiting) = awaited.remove(&request) {
            let _ = waiting.done.send(Ok(()));
        }
        Ok(())
    }
}

fn local(error: Error) -> NetError {
    match error {
        Error::Refused(error) => NetError::new(error.status, "refused", error.message),
        Error::Store(_) => NetError::new(500, LOCAL_FAILURE, "local_failure"),
    }
}

impl ExchangePort for Link {
    fn offer_again(&self) -> NetFuture<'_, ()> {
        Box::pin(async move {
            locked(&self.talk).offered.clear();
            self.offer().await.map_err(local)
        })
    }

    fn exchange(&self) -> NetFuture<'_, ()> {
        Box::pin(async move {
            match &self.inner.extension {
                Some(extension) => {
                    let done = extension.exchange(&self.peer).await;
                    done.map_err(|error| local(error.into()))
                }
                None => Ok(()),
            }
        })
    }
}

/// Authenticates the peer and then serves the connection until it ends.
pub(super) async fn serve(
    inner: Arc<Inner>,
    connection: SwarmConnection,
    noise: [u8; 32],
    number: u64,
    shared: Arc<Mutex<Shared>>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    cancel: Cancel,
) {
    let topics = connection.peer_topics();
    let announced: Vec<String> = inner.joined().into_iter().collect();
    let Ok(who) = in_transaction(&inner.store, |book| book.identity()).await else {
        return;
    };
    let authenticating = authenticate_connection(connection, &who, noise, &announced);
    let session = match cancel.or(authenticating).await {
        Some(Ok(session)) => session,
        Some(Err(error)) => {
            if error.code == "hello_timeout" {
                let topics = topics.snapshot();
                if let Some(extension) = &inner.extension
                    && !topics.is_empty()
                    && !inner.stopped()
                {
                    extension.unanswered(topics);
                }
            } else if error.code != "peer_disconnected" {
                inner.set_error(Some(closing(&net(error))));
            }
            return;
        }
        None => return,
    };
    inner.set_error(None);
    let (id, name) = (session.identity.id.clone(), session.identity.name.clone());
    let seen = crate::sql::write(&inner.store.context.db, move |sql| {
        sql.query(
            "INSERT INTO shared_peers(id,name,last_seen_at) VALUES($1,$2,now()) ON CONFLICT(id) \
             DO UPDATE SET name=excluded.name,last_seen_at=now(),error=NULL",
            &[id.into(), name.into()],
        )?;
        Ok(())
    });
    if let Err(error) = seen.await {
        inner.set_error(Some(closing(&error)));
        return;
    }
    let peer = Peer {
        connection: number,
        identity: session.identity.clone(),
        positions: session.positions,
        local_noise: session.local_noise.clone(),
        remote_noise: session.remote_noise.clone(),
        sender: session.sender(),
    };
    {
        let mut shared = locked(&shared);
        shared.projects.clone_from(&session.projects);
        shared.peer = Some(peer.clone());
    }
    let link = Link {
        inner: inner.clone(),
        peer: peer.clone(),
        projects: session.projects.clone(),
        shared,
        talk: Mutex::default(),
    };
    talk(&link, session, &mut commands, &cancel).await;
    if let Some(extension) = &inner.extension {
        extension.disconnected(peer);
    }
}

async fn talk(
    link: &Link,
    mut session: PeerSession,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    cancel: &Cancel,
) {
    let inner = &link.inner;
    if let Err(error) = link.offer().await {
        inner.set_error(Some(closing(&error)));
        session.close().await;
        return;
    }
    if let Some(extension) = inner.extension.clone() {
        let peer = link.peer.clone();
        tokio::spawn(async move {
            let _ = extension.connected(peer).await;
        });
    }
    // Dropping what is left resolves those waiting: the connection ended.
    let mut awaited: BTreeMap<String, Awaited> = BTreeMap::new();
    loop {
        let deadline = awaited.values().map(|waiting| waiting.until).min();
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)),
                if deadline.is_some() => break,
            command = commands.recv() => match command {
                Some(Command::Offer(done)) => {
                    let offered = link.offer().await;
                    let _ = done.send(());
                    if offered.is_err() {
                        break;
                    }
                }
                Some(Command::Exchange(done)) => {
                    if link.peer.positions && !session.closed() {
                        link.exchange(&mut awaited, done).await;
                    } else {
                        let _ = done.send(Ok(()));
                    }
                }
                None => break,
            },
            frame = session.next_frame() => {
                let handled = match frame {
                    // What was queued behind a destroyed connection is not answered.
                    Ok(Some(_)) if session.closed() => break,
                    Ok(Some(frame)) => {
                        let kind = string_of(frame.value.get("type"));
                        if link.peer.positions && kind.as_deref() == Some("positions_sent") {
                            link.answered(&mut awaited, &frame.value)
                        } else {
                            link.receive(&session, frame).await
                        }
                    }
                    Ok(None) => break,
                    Err(error) if error.code == "peer_disconnected" => break,
                    Err(_) => Err(unexplained()),
                };
                if let Err(error) = handled {
                    inner.set_error(Some(closing(&error)));
                    break;
                }
            }
        }
    }
    session.close().await;
    for (_, waiting) in awaited {
        let _ = waiting.done.send(Ok(()));
    }
    while let Ok(command) = commands.try_recv() {
        if let Command::Exchange(done) = command {
            let _ = done.send(Ok(()));
        }
    }
}
