//! The copy of the channels this hub keeps: what `hub-net` asks of it, how a stored event is
//! applied and what follows a change of members, the project of each channel included.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::modules::ModuleId;
use hub_js::{JsString, JsValue, KeyOrder, canonical};
use hub_net::{
    AdmissionAttempt, AdmissionGrant, AdmissionPort, CommitEvent, CommitResult, JoinAccepted,
    MemberPort, MemberRecord, NetError, NetFuture, OfferAnswer, OfferOutcome, OfferPort,
    OfferStatus, OfferTarget, PositionRow, ProjectOffer, StoredEvent, SyncStore, VerifiedEnvelope,
    authenticate_envelope, code_key, inspect_envelope,
};
use hub_store::Param;
use tokio::sync::OnceCell;
use tokio::task::AbortHandle;

use super::chat::{self, Incoming};
use super::network::{self, Event, Signed};
use super::projects;
use crate::agents::chat::Chat;
use crate::data::{js, object as value, string as string_of};
use crate::error::{Error, Result};
use crate::sharing::projects::Book;
use crate::sharing::publications::in_transaction;
use crate::sql::{exists, one, text};
use crate::store::Store;

const MAX_APPLY_ATTEMPTS: i64 = 20;
const RECONCILE_PENDING: &str = "p2p-reconcile-pending";
/// The expiry is looked at again this often at least, so a computer that slept computes it anew.
const MAX_EXPIRY: i64 = 3_600_000;
const INTERNAL: &str = "Error interno al aplicar un evento inter-hub";

const FOLDER_NOTICE: &str = "El canal se unió, pero la carpeta registrada de esta sesión no pudo \
     usarse para el proyecto compartido (falta, no existe o ya pertenece a otro proyecto). \
     Corrige la carpeta registrada de esta sesión o su asociación; el Hub reintentará \
     automáticamente. También puedes repetir memory_chat_interhub_join con el mismo código desde \
     esta sesión; no hace falta un código nuevo.";
const ASSIGN_NOTICE: &str = "El canal se unió y el proyecto compartido se importó, pero el canal \
     no pudo asignarse a él (ya pertenece a otro proyecto o el proyecto aún no es válido para \
     ambos hubs). El Hub reintentará; también puedes usar chat_interhub_assign_project.";
const IMPORT_NOTICE: &str = "El canal se unió, pero el proyecto compartido no se pudo importar";

/// The session that joins, while the answer of the creator is applied.
pub(super) struct Joining {
    pub caller_id: String,
    pub caller_label: String,
    /// Left by [`AdmissionPort::complete`] for who asked to join.
    pub done: Mutex<Option<Completed>>,
}

pub(super) struct Completed {
    pub joined: network::Joined,
    pub transfer: Option<JsValue>,
    pub legacy: bool,
}

tokio::task_local! {
    pub(super) static JOINING: Arc<Joining>;
}

/// Outcome of importing the project of a channel; no message holds the package.
pub(super) enum ProjectImport {
    Accepted(String),
    Pending(String, String),
    Failed(String, String),
    Superseded(String),
}

fn locked<T>(slot: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a person or a peer is told of a failure.
pub(super) fn reason(error: &Error) -> String {
    match error {
        Error::Refused(error) => error.message.clone(),
        Error::Store(_) => INTERNAL.to_owned(),
    }
}

/// Text received from another hub, as a short plain sentence.
pub(super) fn peer_text(value: &str) -> String {
    let flat = network::clean(value);
    flat.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn refused(error: Error) -> NetError {
    match error {
        Error::Refused(error) => NetError::new(error.status, "refused", error.message),
        Error::Store(_) => NetError::new(500, "local_failure", INTERNAL),
    }
}

type Hook = dyn Fn() + Send + Sync;

pub(super) struct Replica {
    pub store: Store,
    pub chat: Chat,
    me: Weak<Replica>,
    local: OnceLock<String>,
    /// Told when something was appended to a channel.
    announce: OnceLock<Box<Hook>>,
    /// Told when an offered project was imported, which changes the topics to hold.
    imported: OnceLock<Box<Hook>>,
    expiry: Mutex<Option<AbortHandle>>,
    disposed: AtomicBool,
    ready: OnceCell<()>,
    pub last_error: Mutex<Option<String>>,
}

impl Replica {
    pub fn new(store: Store, chat: Chat) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            store,
            chat,
            me: me.clone(),
            local: OnceLock::new(),
            announce: OnceLock::new(),
            imported: OnceLock::new(),
            expiry: Mutex::default(),
            disposed: AtomicBool::new(false),
            ready: OnceCell::new(),
            last_error: Mutex::default(),
        })
    }

    pub fn on_announce(&self, announce: Box<Hook>) {
        let _ = self.announce.set(announce);
    }

    pub fn on_imported(&self, imported: Box<Hook>) {
        let _ = self.imported.set(imported);
    }

    pub fn announce_soon(&self) {
        if let Some(announce) = self.announce.get() {
            announce();
        }
    }

    pub fn dispose(&self) {
        self.disposed.store(true, Ordering::Release);
        if let Some(timer) = locked(&self.expiry).take() {
            timer.abort();
        }
    }

    /// Runs `work` in one write transaction with the shared projects at hand.
    pub async fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Book<'_, '_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        in_transaction(&self.store, work).await
    }

    /// Id of this hub, whose identity is created on first use.
    pub async fn local(&self) -> Result<String> {
        if let Some(local) = self.local.get() {
            return Ok(local.clone());
        }
        let local = self
            .write(|book| Ok(book.identity()?.public().id.clone()))
            .await?;
        Ok(self.local.get_or_init(|| local).clone())
    }

    fn switched_on(&self) -> bool {
        let switches = &self.store.context.switches;
        switches.enabled(ModuleId::Memory) && switches.enabled(ModuleId::Sharing)
    }

    /// Sharing is on and nothing restored still waits to be compared.
    pub fn enabled(&self) -> bool {
        let pending = self.store.context.vault.read(RECONCILE_PENDING);
        let pending = pending.map(|pending| {
            pending.is_some_and(|pending| crate::data::truthy(Some(pending.expose())))
        });
        self.switched_on() && matches!(pending, Ok(false))
    }

    pub async fn usable(&self, project: String, hubs: Vec<String>) -> Result<bool> {
        self.write(move |book| {
            let hubs: Vec<&str> = hubs.iter().map(String::as_str).collect();
            projects::usable(book.sql, &project, &hubs, book.now_ms)
        })
        .await
    }

    /// Releases the projects no longer valid, assigns the channels whose evidence leaves one and
    /// declares those of the channels created here. The channels that were assigned.
    async fn pass(&self, channel: Option<String>) -> Result<Vec<(String, String)>> {
        let only = channel.clone();
        let unlinked = self
            .write(move |book| {
                let local = || Ok(book.identity()?.public().id.clone());
                projects::unlink_invalid(book.sql, only.as_deref(), local, book.now_ms)
            })
            .await?;
        for (channel, reason) in &unlinked {
            let line = format!(
                "interhub: project of channel {channel} unlinked ({})",
                reason.as_str()
            );
            self.store.context.signals.log(&line);
        }
        let ids = match channel.clone() {
            Some(channel) => vec![channel],
            None => self.write(|book| projects::orphan_ids(book.sql)).await?,
        };
        let mut resolved = Vec::new();
        for id in ids {
            let local = self.local().await?;
            let assigned = id.clone();
            let project = self
                .write(move |book| projects::backfill(book.sql, &assigned, &local, book.now_ms))
                .await?;
            resolved.extend(project.map(|project| (id, project)));
        }
        let announced = self.announce_projects(channel).await?;
        if !unlinked.is_empty() || !resolved.is_empty() || announced {
            self.chat.changed();
        }
        Ok(resolved)
    }

    /// Declares in the log the project of every channel created here whose last one differs.
    async fn announce_projects(&self, channel: Option<String>) -> Result<bool> {
        let pending = self
            .write(move |book| {
                let rows = book.sql.query(
                    "SELECT c.id,c.project_id,i.creator_hub_id FROM chat_channels c JOIN \
                     interhub_channels i ON i.channel_id=c.id WHERE c.kind='inter-hub' AND \
                     c.deleted_at IS NULL AND c.project_id IS NOT NULL AND ($1 IS NULL OR c.id=$1) \
                     AND (i.shared_project_hint IS NULL OR i.shared_project_hint<>c.project_id)",
                    &[channel.into()],
                )?;
                Ok(rows
                    .iter()
                    .map(|row| {
                        (
                            text(row, "id"),
                            text(row, "project_id"),
                            text(row, "creator_hub_id"),
                        )
                    })
                    .collect::<Vec<_>>())
            })
            .await?;
        if pending.is_empty() {
            return Ok(false);
        }
        let local = self.local().await?;
        let mut announced = false;
        for (channel, project, creator) in pending {
            // A project that is not an enabled shared one of this hub is never declared.
            if creator != local || !self.usable(project, vec![local.clone()]).await? {
                continue;
            }
            let (declared, hub) = (channel.clone(), local.clone());
            if self
                .write(move |book| network::announce_project(book, &declared, &hub))
                .await?
            {
                self.announce_soon();
                announced = true;
            }
        }
        Ok(announced)
    }

    /// [`Replica::pass`] while sharing is on, with the next expiry watched again after it.
    pub async fn backfill(&self, channel: Option<String>) -> Result<Vec<(String, String)>> {
        if !self.enabled() {
            return Ok(Vec::new());
        }
        let done = self.pass(channel).await;
        // Watched again even after a failure: the previous timer only covered the last pass.
        if let Err(error) = self.schedule_expiry().await {
            self.log("project expiry timer could not be rearmed", &error);
        }
        done
    }

    fn log(&self, what: &str, error: &Error) {
        let line = format!("interhub: {what}: {}", reason(error));
        self.store.context.signals.log(&line);
    }

    /// Settles once the first backfill has run; its failure is only logged.
    pub async fn ready(&self) {
        self.ready
            .get_or_init(|| async {
                if let Err(error) = self.backfill(None).await {
                    self.log("project backfill failed", &error);
                }
            })
            .await;
    }

    /// Backfill of every channel without a project, for callers that must not fail.
    pub async fn reconcile(&self) {
        self.ready().await;
        if let Err(error) = self.backfill(None).await {
            self.log("project reconciliation failed", &error);
        }
    }

    /// Before a restored hub goes back to the network: it runs although the comparison is still
    /// pending, and fails when the projects cannot be followed.
    pub async fn reconcile_strictly(&self) -> Result<()> {
        self.ready().await;
        if self.switched_on() {
            self.pass(None).await?;
        }
        Ok(())
    }

    async fn after_membership(&self, channel: &str) {
        if let Err(error) = self.backfill(Some(channel.to_owned())).await {
            self.log("project backfill after membership failed", &error);
        }
    }

    /// One timer for the next expiry of this hub in a project that has channels.
    async fn schedule_expiry(&self) -> Result<()> {
        if let Some(timer) = locked(&self.expiry).take() {
            timer.abort();
        }
        if !self.enabled() {
            return Ok(());
        }
        let expires = self
            .write(|book| {
                let local = || Ok(book.identity()?.public().id.clone());
                projects::next_expiry(book.sql, local, book.now_ms)
            })
            .await?;
        let Some(expires) = expires else {
            return Ok(());
        };
        if self.disposed.load(Ordering::Acquire) {
            return Ok(());
        }
        let wait = expires
            .saturating_sub(self.store.context.clock.now_ms())
            .clamp(1_000, MAX_EXPIRY);
        let me = self.me.clone();
        let wait = Duration::from_millis(u64::try_from(wait).unwrap_or(1_000));
        let timer = tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            if let Some(replica) = me.upgrade() {
                // Its own task: the pass replaces the timer that started it.
                tokio::spawn(reconcile_later(replica));
            }
        });
        if let Some(previous) = locked(&self.expiry).replace(timer.abort_handle()) {
            previous.abort();
        }
        Ok(())
    }

    /// Applies a stored event here. A failure is recorded to be retried.
    async fn apply(&self, seq: u64, envelope: &VerifiedEnvelope, event: Event) -> bool {
        let done = self.materialize(envelope, event).await;
        let seq = Param::Integer(i64::try_from(seq).unwrap_or(i64::MAX));
        let failure = done.as_ref().err().map(|error| {
            let units = reason(error).encode_utf16().take(300).collect::<Vec<_>>();
            String::from_utf16_lossy(&units)
        });
        let recorded = self
            .write(move |book| {
                match failure {
                    None => book.sql.query(
                        "UPDATE interhub_events SET applied_at=now(),apply_error=NULL WHERE seq=$1",
                        &[seq],
                    )?,
                    Some(failure) => book.sql.query(
                        "UPDATE interhub_events SET apply_attempts=apply_attempts+1,\
                         apply_error=$2 WHERE seq=$1",
                        &[seq, failure.into()],
                    )?,
                };
                Ok(())
            })
            .await;
        done.is_ok() && recorded.is_ok()
    }

    async fn materialize(&self, envelope: &VerifiedEnvelope, event: Event) -> Result<()> {
        let local = self.local().await?;
        match event {
            Event::Chat {
                origin_name,
                payload,
            } => {
                let incoming = Incoming {
                    id: envelope.id.clone(),
                    channel_id: envelope.channel_id.clone(),
                    origin_hub_id: envelope.origin_hub_id.clone(),
                    origin_hub_name: origin_name,
                    origin_agent_id: string_of(envelope.value.get("origin_agent_id")),
                    occurred_at: envelope.occurred_at.clone(),
                    payload,
                };
                let notices = self.enabled();
                let received = self
                    .write(move |book| chat::receive(book, &incoming, &local, notices))
                    .await?;
                if received {
                    self.chat.changed();
                }
            }
            control => {
                let envelope = envelope.clone();
                let channel = envelope.channel_id.clone();
                let changed = self
                    .write(move |book| {
                        network::apply_control(book, &signed(&envelope), &control, &local)
                    })
                    .await?;
                if changed {
                    self.after_membership(&channel).await;
                }
            }
        }
        Ok(())
    }

    /// The checks of an event already stored: the peer that brought it is not asked again, and an
    /// origin removed since is still accepted.
    async fn verify_stored(&self, envelope: JsValue) -> Result<(VerifiedEnvelope, Event)> {
        let local = self.local().await?;
        self.write(move |book| {
            let bytes = canonical(&envelope, KeyOrder::CodeUnits).len();
            let inspected =
                inspect_envelope(&envelope, bytes).map_err(crate::sharing::projects::net)?;
            let refused = |message: &str| Error::Refused(ContractError::new(403, message));
            if !network::is_member(book, &inspected.channel_id, &local)? {
                return Err(refused("Este hub no participa del canal"));
            }
            let origin =
                network::member_record(book, &inspected.channel_id, &inspected.origin_hub_id)?;
            let (identity, _) =
                origin.ok_or_else(|| refused("El origen del evento no pertenece al canal"))?;
            let envelope = authenticate_envelope(inspected, &identity)
                .map_err(crate::sharing::projects::net)?;
            let payload = envelope
                .value
                .get("payload")
                .cloned()
                .unwrap_or(JsValue::Null);
            let event = network::authorize(book, &signed(&envelope), &payload)?;
            Ok((envelope, event))
        })
        .await
    }

    /// Events stored before what they depend on are applied once it arrives.
    pub async fn retry_pending(&self) -> Result<()> {
        for _ in 0..5 {
            let rows = self
                .write(|book| {
                    let rows = book.sql.query(
                        "SELECT seq,envelope FROM interhub_events WHERE applied_at IS NULL AND \
                         apply_attempts<$1 ORDER BY seq LIMIT 200",
                        &[Param::Integer(MAX_APPLY_ATTEMPTS)],
                    )?;
                    let stored = rows.iter().map(|row| {
                        let envelope = row.json("envelope")?.cloned().unwrap_or(JsValue::Null);
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let seq = row.number("seq").unwrap_or_default() as u64;
                        Ok((seq, envelope))
                    });
                    stored.collect::<Result<Vec<_>>>()
                })
                .await?;
            let mut applied = 0;
            for (seq, envelope) in rows {
                match self.verify_stored(envelope).await {
                    Ok((envelope, event)) => {
                        applied += usize::from(self.apply(seq, &envelope, event).await);
                    }
                    Err(error) => {
                        let failure = reason(&error);
                        self.write(move |book| {
                            book.sql.query(
                                "UPDATE interhub_events SET apply_attempts=$2,apply_error=$3 \
                                 WHERE seq=$1",
                                &[
                                    Param::Integer(i64::try_from(seq).unwrap_or(i64::MAX)),
                                    Param::Integer(MAX_APPLY_ATTEMPTS),
                                    failure.into(),
                                ],
                            )?;
                            Ok(())
                        })
                        .await?;
                    }
                }
            }
            if applied == 0 {
                break;
            }
            self.chat.changed();
        }
        Ok(())
    }

    /// Imports the project received from the creator with the folder of the session `leader`, and
    /// then assigns the channel to it. The package is neither logged, stored nor returned.
    pub async fn import_project(
        &self,
        channel: &str,
        leader: &str,
        packet: JsValue,
        assign: bool,
    ) -> Result<ProjectImport> {
        let project = projects::project_of(&packet);
        let (id, of) = (channel.to_owned(), project.clone());
        let attempt = self
            .write(move |book| network::begin_attempt(book, &id, &of))
            .await?;
        let session = leader.to_owned();
        let (cli, folder) = self
            .write(move |book| {
                let row = one(
                    book.sql,
                    "SELECT cli_kind,native_cwd FROM chat_sessions WHERE id=$1",
                    &[session.into()],
                )?;
                let read = |name: &str| {
                    row.as_ref()
                        .and_then(|row| row.text(name))
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                };
                Ok((read("cli_kind"), read("native_cwd")))
            })
            .await?;
        let finish = async |pending: Option<(String, String)>| {
            let Some(attempt) = attempt.clone() else {
                return false;
            };
            let channel = channel.to_owned();
            let done = self
                .write(move |book| {
                    let pending = pending
                        .as_ref()
                        .map(|(project, reason)| (project.as_str(), reason.as_str()));
                    network::finish_attempt(book, &channel, &attempt, pending)
                })
                .await;
            done.unwrap_or(false)
        };
        let actor = format!(
            "agent:{}:{}",
            cli.as_deref().unwrap_or("mcp"),
            leader.chars().take(8).collect::<String>()
        );
        let id = project.clone();
        let imported = async {
            let checked = id.clone();
            let needs = self
                .write(move |book| book.needs_local_folder(&checked))
                .await?;
            if needs {
                let Some(folder) = folder.clone() else {
                    return Ok(Some(FOLDER_NOTICE));
                };
                let checked = id.clone();
                let prepared = self
                    .write(move |book| {
                        book.prepare_local_folder(&checked, Some(&folder))
                            .map(|_| ())
                    })
                    .await;
                match prepared {
                    Ok(()) => {}
                    Err(Error::Refused(error)) if matches!(error.status, 409 | 422) => {
                        return Ok(Some(FOLDER_NOTICE));
                    }
                    Err(error) => return Err(error),
                }
            }
            let folder = folder.filter(|_| needs);
            self.write(move |book| {
                let accepted = book.accept_invitation(&packet, folder.as_deref(), None, &actor)?;
                accepted.answer().map(|_| ())
            })
            .await?;
            self.store.changed();
            // As after every import: a channel without a project may have one now.
            self.reconcile().await;
            if let Some(imported) = self.imported.get() {
                imported();
            }
            if !assign {
                return Ok(None);
            }
            let local = self.local().await?;
            let (session, chosen, of) = (leader.to_owned(), channel.to_owned(), id.clone());
            let assigned = self
                .write(move |book| {
                    // Losing to a reconciliation that assigned this same project is a success.
                    let _ = crate::sql::savepoint(book.sql, |sql| {
                        projects::assign(sql, &local, &session, &chosen, &of, book.now_ms)
                    });
                    let row = one(
                        book.sql,
                        "SELECT project_id FROM chat_channels WHERE id=$1",
                        &[chosen.as_str().into()],
                    )?;
                    Ok(row.is_some_and(|row| row.text("project_id") == Some(of.as_str())))
                })
                .await?;
            self.chat.changed();
            Ok::<_, Error>((!assigned).then_some(ASSIGN_NOTICE))
        }
        .await;
        Ok(match imported {
            Ok(None) => match finish(None).await {
                true => ProjectImport::Accepted(project),
                false => ProjectImport::Superseded(project),
            },
            Ok(Some(notice)) => match finish(Some((project.clone(), notice.to_owned()))).await {
                true => {
                    self.chat.changed();
                    ProjectImport::Pending(project, notice.to_owned())
                }
                false => ProjectImport::Superseded(project),
            },
            Err(error) => {
                let detail = match &error {
                    Error::Refused(error) => format!(" ({})", peer_text(&error.message)),
                    Error::Store(_) => String::new(),
                };
                let message = format!(
                    "{IMPORT_NOTICE}{detail}. Acéptalo con otra carpeta mediante \
                     memory_shared_join si el creador te comparte una invitación, o pide al \
                     creador que lo vuelva a ofrecer."
                );
                match finish(Some((project.clone(), message.clone()))).await {
                    true => ProjectImport::Failed(project, message),
                    false => ProjectImport::Superseded(project),
                }
            }
        })
    }

    /// Joiner side of an offer of the creator of a channel.
    async fn accept(
        &self,
        offer: ProjectOffer,
        creator: InterhubPeerIdentity,
    ) -> Result<OfferOutcome> {
        let local = self.local().await?;
        let (channel, hub) = (offer.channel_id.clone(), local.clone());
        let found = self
            .write(move |book| {
                let row = one(
                    book.sql,
                    "SELECT c.project_id,m.leader_session_id FROM chat_channels c JOIN \
                     interhub_members m ON m.channel_id=c.id AND m.hub_id=$2 AND m.removed_at IS \
                     NULL WHERE c.id=$1",
                    &[channel.into(), hub.into()],
                )?;
                Ok(row.map(|row| {
                    let filled = |name: &str| {
                        row.text(name)
                            .filter(|value| !value.is_empty())
                            .map(str::to_owned)
                    };
                    (filled("project_id"), filled("leader_session_id"))
                }))
            })
            .await?;
        let outcome = |status, message: &str| OfferOutcome {
            status,
            message: Some(JsString::from(message)),
        };
        let Some((current, Some(leader))) = found else {
            let message = "El canal no tiene un líder local que pueda importar el proyecto.";
            return Ok(outcome(OfferStatus::Rejected, message));
        };
        if creator.id == local {
            let message = "El canal no tiene un líder local que pueda importar el proyecto.";
            return Ok(outcome(OfferStatus::Rejected, message));
        }
        // Another project chosen here wins: the membership is imported and the channel kept.
        let assign = current.is_none_or(|current| current == offer.project_id);
        let imported = self
            .import_project(&offer.channel_id, &leader, offer.packet, assign)
            .await?;
        let accepted = OfferOutcome {
            status: OfferStatus::Accepted,
            message: None,
        };
        Ok(match imported {
            ProjectImport::Accepted(_) => accepted,
            ProjectImport::Pending(_, message) => outcome(OfferStatus::Pending, &message),
            ProjectImport::Failed(_, message) => outcome(OfferStatus::Rejected, &message),
            ProjectImport::Superseded(project) => {
                match self.usable(project, vec![local, creator.id]).await? {
                    true => accepted,
                    false => outcome(
                        OfferStatus::Pending,
                        "Otra operación cambió la asociación local; se reintentará.",
                    ),
                }
            }
        })
    }
}

/// The pass of the expiry timer, which the pass itself arms: the declared type ends the cycle
/// between the two futures.
fn reconcile_later(replica: Arc<Replica>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move { replica.reconcile().await })
}

pub(super) fn signed(envelope: &VerifiedEnvelope) -> Signed<'_> {
    Signed {
        id: &envelope.id,
        channel_id: &envelope.channel_id,
        origin_hub_id: &envelope.origin_hub_id,
        kind: &envelope.kind,
        occurred_at: &envelope.occurred_at,
    }
}

impl Replica {
    fn ask<'a, T: Send + 'static>(
        &'a self,
        work: impl FnOnce(&Book<'_, '_>) -> Result<T> + Send + 'static,
    ) -> NetFuture<'a, T> {
        Box::pin(async move { self.write(work).await.map_err(refused) })
    }
}

impl MemberPort for Replica {
    fn local_hub_id(&self) -> NetFuture<'_, String> {
        Box::pin(async move { self.local().await.map_err(refused) })
    }

    fn is_member<'a>(&'a self, channel_id: &'a str, hub_id: &'a str) -> NetFuture<'a, bool> {
        let (channel, hub) = (channel_id.to_owned(), hub_id.to_owned());
        self.ask(move |book| network::is_member(book, &channel, &hub))
    }

    fn member_channels(&self) -> NetFuture<'_, Vec<String>> {
        Box::pin(async move {
            let local = self.local().await.map_err(refused)?;
            self.ask(move |book| network::member_channels(book, &local))
                .await
        })
    }

    fn member<'a>(
        &'a self,
        channel_id: &'a str,
        hub_id: &'a str,
    ) -> NetFuture<'a, Option<MemberRecord>> {
        let (channel, hub) = (channel_id.to_owned(), hub_id.to_owned());
        self.ask(move |book| {
            let found = network::member_record(book, &channel, &hub)?;
            Ok(found.map(|(identity, removed)| MemberRecord { identity, removed }))
        })
    }

    fn channel_creator<'a>(&'a self, channel_id: &'a str) -> NetFuture<'a, Option<String>> {
        let channel = channel_id.to_owned();
        self.ask(move |book| network::creator_of(book, &channel))
    }
}

impl SyncStore for Replica {
    fn last_sequence<'a>(&'a self, channel_id: &'a str) -> NetFuture<'a, u64> {
        let channel = channel_id.to_owned();
        self.ask(move |book| network::last_sequence(book, &channel))
    }

    fn page<'a>(
        &'a self,
        channel_id: &'a str,
        after: u64,
        limit: usize,
    ) -> NetFuture<'a, Vec<StoredEvent>> {
        let channel = channel_id.to_owned();
        self.ask(move |book| {
            let rows = book.sql.query(
                "SELECT seq,origin_hub_id,envelope FROM interhub_events WHERE channel_id=$1 AND \
                 seq>$2 ORDER BY seq LIMIT $3",
                &[
                    channel.into(),
                    Param::Integer(i64::try_from(after).unwrap_or(i64::MAX)),
                    Param::Integer(i64::try_from(limit).unwrap_or(i64::MAX)),
                ],
            )?;
            let events = rows.iter().map(|row| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let seq = row.number("seq").unwrap_or_default() as u64;
                let envelope = row.json("envelope")?.cloned().unwrap_or(JsValue::Null);
                Ok(StoredEvent { seq, envelope })
            });
            events.collect()
        })
    }

    fn is_voided(&self, seq: u64) -> NetFuture<'_, bool> {
        self.ask(move |book| {
            exists(
                book.sql,
                "SELECT seq FROM p2p_voided WHERE kind='interhub_events' AND seq=$1",
                &[Param::Integer(i64::try_from(seq).unwrap_or(i64::MAX))],
            )
        })
    }

    fn position_rows<'a>(&'a self, channel_id: &'a str) -> NetFuture<'a, Vec<PositionRow>> {
        let channel = channel_id.to_owned();
        self.ask(move |book| {
            let rows = book.sql.query(
                "SELECT id,origin_hub_id AS signer,envelope->>'origin_seq' AS origin_seq FROM \
                 interhub_events WHERE channel_id=$1 ORDER BY signer,id",
                &[channel.into()],
            )?;
            Ok(rows
                .iter()
                .map(|row| PositionRow {
                    id: text(row, "id"),
                    signer: text(row, "signer"),
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    origin_seq: row
                        .number("origin_seq")
                        .filter(|seq| seq.fract() == 0.0 && *seq > 0.0)
                        .map(|seq| seq as u64),
                })
                .collect())
        })
    }

    fn has_event<'a>(&'a self, id: &'a str) -> NetFuture<'a, bool> {
        let id = id.to_owned();
        self.ask(move |book| {
            exists(
                book.sql,
                "SELECT 1 FROM interhub_events WHERE id=$1",
                &[id.into()],
            )
        })
    }

    fn commit_event(&self, command: CommitEvent) -> NetFuture<'_, CommitResult> {
        Box::pin(async move {
            let local = self.local().await.map_err(refused)?;
            let CommitEvent { via, envelope } = command;
            let own = envelope.origin_hub_id == local;
            let stored = envelope.clone();
            let (seq, event) = self
                .write(move |book| {
                    let payload = stored
                        .value
                        .get("payload")
                        .cloned()
                        .unwrap_or(JsValue::Null);
                    let event = network::authorize(book, &signed(&stored), &payload)?;
                    let entry = hub_store::sequences::Stored {
                        log: hub_store::sequences::Log::InterhubEvents,
                        signer: &stored.origin_hub_id,
                        at: &stored.occurred_at,
                        id: &stored.id,
                        origin_seq: stored.origin_seq,
                    };
                    let seq = network::insert(
                        book,
                        &entry,
                        &stored.channel_id,
                        &stored.value,
                        &via,
                        own,
                    )?;
                    Ok((seq, event))
                })
                .await
                .map_err(refused)?;
            // Events of this hub that come back are stored without being applied.
            if let Some(seq) = seq
                && !own
            {
                self.apply(seq, &envelope, event).await;
            }
            Ok(CommitResult {
                stored: seq.is_some(),
                local_seq: seq,
            })
        })
    }
}

impl AdmissionPort for Replica {
    fn admit(&self, attempt: AdmissionAttempt) -> NetFuture<'_, Option<AdmissionGrant>> {
        Box::pin(async move {
            let asked = attempt.clone();
            let admitted = self
                .write(move |book| {
                    let leader = (
                        asked.leader.id.to_string_lossy(),
                        asked.leader.label.to_string_lossy(),
                    );
                    network::admit(
                        book,
                        &asked.peer,
                        (&leader.0, &leader.1),
                        i64::from(asked.protocol),
                        |code| asked.proof_valid(&code_key(code)).unwrap_or(false),
                    )
                })
                .await
                .map_err(refused)?;
            let Some(admitted) = admitted else {
                return Ok(None);
            };
            if admitted.added {
                self.after_membership(&admitted.channel_id).await;
            }
            let mut project = None;
            if attempt.protocol == 2 {
                let local = self.local().await.map_err(refused)?;
                let (channel, joiner) = (admitted.channel_id.clone(), attempt.peer.clone());
                // Outside the admission: a failure here leaves the membership in place.
                let granted = self
                    .write(move |book| network::project_transfer(book, &channel, &joiner, &local))
                    .await;
                project = Some(granted.unwrap_or_else(|error| {
                    value([
                        ("status", js("unavailable")),
                        ("message", js(network::refusal(&error))),
                    ])
                }));
                self.store.changed();
            }
            Ok(Some(AdmissionGrant {
                key: code_key(&admitted.code),
                channel_id: admitted.channel_id,
                roster: admitted.roster,
                project,
            }))
        })
    }

    fn complete(&self, accepted: JoinAccepted) -> NetFuture<'_, ()> {
        Box::pin(async move {
            let joining = JOINING
                .try_with(Arc::clone)
                .map_err(|_| NetError::new(500, "join_state_invalid", INTERNAL))?;
            let caller = (joining.caller_id.clone(), joining.caller_label.clone());
            let (peer, roster, legacy) = (accepted.peer, accepted.roster, accepted.legacy);
            let joined = self
                .write(move |book| {
                    let joined = network::complete_join(
                        book,
                        (&caller.0, &caller.1),
                        &peer,
                        &roster,
                        None,
                        !legacy,
                    )?;
                    if joined.leader_changed {
                        let identity = book.identity()?;
                        let membership = value([
                            ("action", js("joined")),
                            ("hub_id", js(identity.public().id.as_str())),
                            ("leader_id", js(caller.0.as_str())),
                            ("leader_label", js(caller.1.as_str())),
                            ("peer_public_key", js(identity.public().signing.as_str())),
                            (
                                "peer_identity",
                                crate::sharing::policy::identity_value(identity.public()),
                            ),
                        ]);
                        network::append(book, &joined.channel_id, "membership", membership, None)?;
                    }
                    Ok(joined)
                })
                .await
                .map_err(refused)?;
            *locked(&joining.done) = Some(Completed {
                joined,
                transfer: accepted.project,
                legacy,
            });
            Ok(())
        })
    }
}

impl OfferPort for Replica {
    fn pending_offers(&self, _now_ms: i64) -> NetFuture<'_, Vec<OfferTarget>> {
        Box::pin(async move {
            let local = self.local().await.map_err(refused)?;
            self.ask(move |book| {
                Ok(network::pending_offers(book, &local)?
                    .into_iter()
                    .map(|pending| OfferTarget {
                        channel_id: pending.channel_id,
                        hub_id: pending.hub_id,
                    })
                    .collect())
            })
            .await
        })
    }

    fn build_offer<'a>(
        &'a self,
        target: &'a OfferTarget,
        _now_ms: i64,
    ) -> NetFuture<'a, Option<ProjectOffer>> {
        Box::pin(async move {
            let local = self.local().await.map_err(refused)?;
            let target = target.clone();
            self.ask(move |book| {
                let pending = network::pending_offers(book, &local)?;
                let pending = pending.into_iter().find(|pending| {
                    pending.channel_id == target.channel_id && pending.hub_id == target.hub_id
                });
                let Some(pending) = pending else {
                    return Ok(None);
                };
                let offer = network::build_offer(book, &pending, &local)?;
                Ok(offer.map(|offer| ProjectOffer {
                    request: offer.request,
                    channel_id: pending.channel_id,
                    project_id: pending.project_id,
                    policy_hash: offer.policy_hash,
                    packet: offer.packet,
                }))
            })
            .await
        })
    }

    fn record_offer_result(&self, answer: OfferAnswer, _now_ms: i64) -> NetFuture<'_, ()> {
        self.ask(move |book| {
            network::record_offer_result(
                book,
                &answer.channel_id,
                &answer.hub_id,
                &answer.request,
                &answer.project_id,
                &answer.policy_hash,
                answer.status.as_str(),
            )
        })
    }

    fn accept_offer(
        &self,
        offer: ProjectOffer,
        creator: InterhubPeerIdentity,
    ) -> NetFuture<'_, OfferOutcome> {
        Box::pin(async move { self.accept(offer, creator).await.map_err(refused) })
    }
}
