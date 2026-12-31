//! The chat between agents, as each caller asks for it: every operation is one transaction, and
//! what the disk or Git answer is known before it starts.

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::core::sha256;
use hub_contracts::error::{check, parse};
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::Schema;
use hub_js::JsValue;
use hub_store::vault::Vault;
use hub_store::{Row, Transaction};
use serde_json::Value;
use tokio::sync::watch;

use super::archive::{self, Timing};
use super::channels::{misplaced, relocate};
use super::folders::{Declared, Place};
use super::leadership::{Actor, Refusals};
use super::presence::presence;
use super::reading::{self, Readable};
use super::room::{Asker, Room, id_of, named, open, refused};
use super::sessions::{self, Enrolled, Event};
use super::{channels, leadership, messages, threads, work};
use crate::caller::AgentContext;
use crate::context::Clock;
use crate::data::new_id;
use crate::error::Result;
use crate::sql::{one, text};
use crate::store::Store;

/// Whether the program of an agent may ask how much quota it has left.
pub type Quotas = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Whether an agent may use the chat, by its id.
pub type Allowed = Arc<dyn Fn(&str) -> bool + Send + Sync>;

const CLOSED: &str = "Sólo una sesión de agente abierta puede participar";

fn schema(operation: &str) -> Option<&'static LazyLock<Schema>> {
    Some(match operation {
        "chat_ack" => &messages::ACK,
        "chat_agents" => &channels::AGENTS,
        "chat_channels" => &channels::CHANNELS,
        "chat_clean_agents" => &archive::CLEAN,
        "chat_close_channel" => &channels::CLOSE,
        "chat_create_channel" => &channels::CREATE,
        "chat_delete_channel" => &channels::DELETE,
        "chat_inbox" => &messages::INBOX,
        "chat_join" => &sessions::JOIN,
        "chat_kick" => &leadership::KICK,
        "chat_propose_archive" => &archive::PROPOSE,
        "chat_read" => &threads::READ,
        "chat_read_decide" => &reading::DECIDE,
        "chat_read_interest" => &reading::INTEREST,
        "chat_read_request" => &reading::REQUEST,
        "chat_read_revoke" => &reading::REVOKE,
        "chat_resolve" => &threads::RESOLVE,
        "chat_resolve_target" => &threads::TARGET,
        "chat_send" => &messages::SEND,
        "chat_set_nick" => &sessions::NICKNAME,
        "chat_take_leadership" => &leadership::TAKE,
        "chat_threads" => &threads::THREADS,
        "chat_work_list" => &work::LIST,
        "chat_work_update" => &work::UPDATE,
        _ => return None,
    })
}

/// One call of an operation.
#[derive(Clone, Debug)]
struct Asked {
    operation: String,
    raw: Value,
    agent: Option<AgentContext>,
}

impl Asked {
    fn key(&self) -> Option<&str> {
        self.raw["session_key"].as_str()
    }

    fn asker(&self) -> Option<Asker<'_>> {
        let agent = self.agent.as_ref()?;
        Some(Asker {
            agent,
            key: self.key(),
        })
    }

    /// History without a key leaves no mark, so it does not wait for whoever writes.
    fn only_reads(&self) -> bool {
        match self.operation.as_str() {
            "chat_agents"
            | "chat_channels"
            | "chat_resolve_target"
            | "chat_threads"
            | "chat_work_list" => true,
            "chat_read" => self.key().is_none(),
            operation => schema(operation).is_none(),
        }
    }
}

/// Who asks and for what, once both are known to be good.
struct Entered {
    input: Value,
    /// Of an agent, except when it registers or names itself.
    caller: Option<Row>,
}

/// What a read finds before it answers.
enum Reading {
    Answer(JsValue),
    /// The activity of this session has to be written first.
    Active(String),
}

impl Room<'_, '_> {
    fn enter(&self, asked: &Asked) -> Result<Entered> {
        let operation = asked.operation.as_str();
        if let Some(asker) = asked.asker() {
            self.not_removed(asker)?;
        }
        if ["chat_inbox", "chat_ack"].contains(&operation) {
            self.cancel_stale_notices()?;
        }
        let unknown = "Operación de chat inexistente";
        let schema = schema(operation).ok_or_else(|| refused(404, unknown))?;
        let input = parse(schema, Some(&asked.raw))?;
        let registers = ["chat_join", "chat_set_nick"].contains(&operation);
        let caller = match asked.asker().filter(|_| !registers) {
            Some(asker) => Some(self.registered(asker)?),
            None => None,
        };
        Ok(Entered { input, caller })
    }

    /// An agent reads what is of its project and of its teams, and the person everything.
    fn readable(&self, entered: &Entered) -> Result<Option<Readable>> {
        let Some(caller) = &entered.caller else {
            return Ok(None);
        };
        Readable::of(self.sql, &id_of(caller), self.now).map(Some)
    }

    /// The session whose activity has to be written.
    fn due(&self, entered: &Entered) -> Result<Option<String>> {
        let Some(caller) = &entered.caller else {
            return Ok(None);
        };
        let session = id_of(caller);
        let due = archive::activity_is_due(self.sql, &session, self.timing, self.now)?;
        Ok(due.then_some(session))
    }

    /// The open session that takes part.
    fn acting(&self, asked: &Asked) -> Result<Row> {
        let asker = asked.asker().ok_or_else(|| refused(403, CLOSED))?;
        let who = self.identity(Some(asker))?;
        check(open(&who), CLOSED, 403)?;
        let unnamed = ["chat_set_nick", "chat_inbox", "chat_ack", "chat_work_list"];
        let message = "Elegí tu propio nick con chat_set_nick antes de participar.";
        let ready = named(&who) || unnamed.contains(&asked.operation.as_str());
        check(ready, message, 409)?;
        Ok(who)
    }

    fn reads(&self, asked: &Asked, entered: &Entered) -> Result<JsValue> {
        let input = &entered.input;
        if asked.operation == "chat_work_list" {
            return self.work(&self.acting(asked)?, input);
        }
        let readable = self.readable(entered)?;
        let readable = readable.as_ref();
        match asked.operation.as_str() {
            "chat_channels" => self.channels(input, readable),
            "chat_agents" => self.agents(input, readable),
            "chat_threads" => self.threads(input, readable),
            "chat_resolve_target" => self.target(input, readable),
            "chat_read" => Ok(self.read(input, asked.asker(), readable)?.0),
            _ => Err(ContractError::internal().into()),
        }
    }

    /// Also tells whether anybody has to know about it. `turn` is the one that was open when the
    /// request arrived.
    fn writes(
        &self,
        asked: &Asked,
        turn: Option<&str>,
        place: Option<&Place>,
        refusals: &Refusals,
    ) -> Result<(JsValue, bool)> {
        let entered = self.enter(asked)?;
        let input = &entered.input;
        if let Some(caller) = &entered.caller {
            self.active(&id_of(caller))?;
        }
        let asker = |message: &str| asked.asker().ok_or_else(|| refused(403, message));
        let caller = |message: &str| entered.caller.as_ref().ok_or_else(|| refused(403, message));
        let answer = match asked.operation.as_str() {
            "chat_read" => {
                let readable = self.readable(&entered)?;
                return self.read(input, asked.asker(), readable.as_ref());
            }
            "chat_kick" => {
                let message = "Sólo el líder puede usar esta herramienta; la persona usa el \
                               control de la UI";
                self.kick(input, Actor::Agent(asker(message)?))?
            }
            "chat_delete_channel" => {
                let message = "Usá el control de la UI para eliminar canales como persona.";
                let actor = Actor::Agent(asker(message)?);
                self.delete_channel(input, actor)?.0
            }
            "chat_clean_agents" => {
                let message = "Sólo el líder del canal limpia su lista de agentes, desde su \
                               terminal.";
                let (caller, timing) = (caller(message)?, self.timing);
                archive::clean(self.sql, caller, input, presence, timing, self.now)?
            }
            "chat_propose_archive" => {
                let message = "Sólo el líder del canal propone archivarlo, desde su terminal.";
                archive::propose(self.sql, caller(message)?, input, self.timing, self.now)?
            }
            "chat_join" => {
                let asker = asker("Sólo los agentes pueden registrarse")?;
                self.join(asker, &new_id(), place)?.answer()
            }
            _ => self.acts(asked, input, turn, refusals)?,
        };
        Ok((answer, true))
    }

    fn acts(
        &self,
        asked: &Asked,
        input: &Value,
        turn: Option<&str>,
        refusals: &Refusals,
    ) -> Result<JsValue> {
        let who = self.acting(asked)?;
        match asked.operation.as_str() {
            "chat_read_interest" => reading::interest(self.sql, &who, input, self.now),
            "chat_read_request" => reading::request(self.sql, &who, input, self.now),
            "chat_read_decide" => reading::decide(self.sql, &who, input, self.now),
            "chat_read_revoke" => reading::revoke(self.sql, &who, input),
            "chat_take_leadership" => self.take_leadership(&who, input, refusals),
            "chat_work_update" => self.update_work(&who, input),
            "chat_create_channel" => Ok(self.create_channel(&who, input)?.told.into_value()),
            "chat_close_channel" => self.close_channel(&who, input),
            "chat_set_nick" => self.choose_nickname(&who, input),
            "chat_inbox" => self.inbox(&who, input),
            operation => {
                self.seen(&id_of(&who))?;
                match operation {
                    "chat_ack" => self.acknowledge(&who, input),
                    "chat_resolve" => self.resolve(&who, input),
                    "chat_send" => self.send(&who, input, turn),
                    _ => Err(ContractError::internal().into()),
                }
            }
        }
    }
}

/// What a room needs besides its transaction.
#[derive(Clone)]
struct Setting {
    vault: Arc<Vault>,
    clock: Arc<dyn Clock>,
    sharing: bool,
    timing: Timing,
    quotas: Quotas,
}

impl Setting {
    fn room<'a, 't>(&'a self, sql: &'a Transaction<'t>) -> Room<'a, 't> {
        Room {
            sql,
            vault: &self.vault,
            now: self.clock.now_ms(),
            sharing: self.sharing,
            timing: self.timing,
            quotas: &*self.quotas,
        }
    }
}

#[derive(Clone)]
pub struct Chat {
    pub store: Store,
    pub(super) timing: Timing,
    quotas: Quotas,
    changes: watch::Sender<u64>,
}

impl Chat {
    pub fn new(store: Store, timing: Timing, quotas: Quotas) -> Self {
        Self {
            store,
            timing,
            quotas,
            changes: watch::Sender::new(0),
        }
    }

    /// Moves whenever something may have to be delivered.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn changed(&self) {
        self.changes
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Whether the program of `agent` may ask how much quota it has left.
    pub(super) fn may_ask(&self, agent: &str) -> bool {
        (self.quotas)(agent)
    }

    fn setting(&self) -> Setting {
        let context = &self.store.context;
        Setting {
            vault: context.vault.clone(),
            clock: context.clock.clone(),
            sharing: [ModuleId::Sharing, ModuleId::Memory]
                .iter()
                .all(|module| context.switches.enabled(*module)),
            timing: self.timing,
            quotas: self.quotas.clone(),
        }
    }

    pub async fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Room<'_, '_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let setting = self.setting();
        self.store.read(move |sql| work(&setting.room(sql))).await
    }

    /// Whoever calls it tells the change.
    pub async fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Room<'_, '_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let setting = self.setting();
        let db = &self.store.context.db;
        crate::sql::write(db, move |sql| work(&setting.room(sql))).await
    }

    /// The registered session behind a tool that another module answers, marked as active.
    pub async fn asker(&self, agent: &AgentContext, key: Option<&str>) -> Result<Row> {
        let (agent, key) = (agent.clone(), key.map(str::to_owned));
        let timing = self.timing;
        self.write(move |room| {
            let who = room.registered(Asker {
                agent: &agent,
                key: key.as_deref(),
            })?;
            if who.text("closed_at").is_some() {
                return Err(refused(403, "La sesión de colaboración está cerrada"));
            }
            let session = who.text("id").unwrap_or_default();
            archive::mark_activity(room.sql, session, timing, room.now)?;
            Ok(who)
        })
        .await
    }

    pub async fn call(
        &self,
        operation: &str,
        raw: Option<&JsValue>,
        agent: Option<&AgentContext>,
    ) -> Result<JsValue> {
        let asked = Asked {
            operation: operation.to_owned(),
            raw: raw.map_or_else(|| Value::Object(Default::default()), JsValue::to_serde),
            agent: agent.cloned(),
        };
        if asked.only_reads() {
            return self.look(asked).await;
        }
        let turn = self.open_turn(&asked).await?;
        let place = match operation {
            "chat_join" => self.place_to_join(&asked).await?,
            _ => None,
        };
        let refusals = Refusals::default();
        let slot = refusals.clone();
        let done = self
            .write(move |room| room.writes(&asked, turn.as_deref(), place.as_ref(), &slot))
            .await;
        match done {
            Ok((answer, changed)) => {
                if changed {
                    self.changed();
                }
                Ok(answer)
            }
            Err(error) => {
                let refusal = refusals.lock().ok().and_then(|mut slot| slot.take());
                if let Some(refusal) = refusal {
                    // The answer is the refusal, whether or not it could be kept.
                    let _ = self.write(move |room| room.audit(&refusal)).await;
                }
                Err(error)
            }
        }
    }

    /// The turn of the session, before the request waits for its place to write: one that starts
    /// meanwhile does not get what the previous one sent.
    async fn open_turn(&self, asked: &Asked) -> Result<Option<String>> {
        let Some(agent) = asked.agent.as_ref() else {
            return Ok(None);
        };
        if asked.operation != "chat_send" {
            return Ok(None);
        }
        let (column, id) = match asked.key() {
            Some(key) => ("s.key_hash", sha256(key.as_bytes())),
            None => ("s.id", agent.session_id.clone()),
        };
        let agent = agent.agent_id.clone();
        let latest = move |room: &Room<'_, '_>| {
            let query = format!(
                "SELECT t.turn_id FROM chat_turns t JOIN chat_sessions s ON s.id=t.session_id \
                 WHERE s.agent_id=$1 AND {column}=$2 ORDER BY t.opened_at DESC LIMIT 1"
            );
            let turn = one(room.sql, &query, &[agent.into(), id.into()])?;
            Ok(turn.map(|turn| text(&turn, "turn_id")))
        };
        self.read(latest).await
    }

    /// Where a session works that registers for the first time.
    async fn place_to_join(&self, asked: &Asked) -> Result<Option<Place>> {
        let Some(agent) = asked.agent.clone() else {
            return Ok(None);
        };
        let path = asked.raw["path"].as_str().map(str::to_owned);
        let asked = asked.clone();
        let known = move |room: &Room<'_, '_>| {
            let entered = room.enter(&asked)?;
            let Some(asker) = asked.asker() else {
                return Ok(true);
            };
            Ok(match entered.input["session_key"].as_str() {
                Some(key) => room.known_key(key)?.is_some(),
                None => room.native(asker)?.is_some(),
            })
        };
        match self.read(known).await? {
            true => Ok(None),
            false => Place::of(&self.store, &agent, path.as_deref())
                .await
                .map(Some),
        }
    }

    async fn look(&self, asked: Asked) -> Result<JsValue> {
        if asked.operation == "chat_channels" {
            return self.look_at_channels(asked).await;
        }
        let asked = Arc::new(asked);
        let (first, second) = (asked.clone(), asked);
        let found = self.read(move |room| {
            let entered = room.enter(&first)?;
            if let Some(due) = room.due(&entered)? {
                return Ok(Reading::Active(due));
            }
            room.reads(&first, &entered).map(Reading::Answer)
        });
        match found.await? {
            Reading::Answer(answer) => Ok(answer),
            Reading::Active(session) => {
                self.write(move |room| room.active(&session)).await?;
                self.read(move |room| room.reads(&second, &room.enter(&second)?))
                    .await
            }
        }
    }

    /// The projects of the channels follow the folders, which are on the disk.
    async fn look_at_channels(&self, asked: Asked) -> Result<JsValue> {
        let asked = Arc::new(asked);
        let first = asked.clone();
        let (due, readable) = self
            .read(move |room| {
                let entered = room.enter(&first)?;
                Ok((room.due(&entered)?, room.readable(&entered)?))
            })
            .await?;
        let declared = Declared::of(&self.store).await?;
        let moved = self
            .read(move |room| misplaced(room.sql, &declared))
            .await?;
        if due.is_some() || !moved.is_empty() {
            let keep = move |room: &Room<'_, '_>| {
                if let Some(session) = due {
                    room.active(&session)?;
                }
                relocate(room.sql, moved)
            };
            self.write(keep).await?;
        }
        self.read(move |room| {
            let entered = room.enter(&asked)?;
            room.channels(&entered.input, readable.as_ref())
        })
        .await
    }

    /// What the program of an agent tells of its session through its hook.
    pub async fn lifecycle(&self, agent: &AgentContext, event: Event) -> Result<Enrolled> {
        let key = event.key.clone();
        let known = self.read(move |room| Ok(room.known_key(&key)?.is_some()));
        let place = match known.await? {
            true => None,
            false => Some(Place::of(&self.store, agent, None).await?),
        };
        let agent = agent.clone();
        let enrolled = self
            .write(move |room| {
                let asker = Asker {
                    agent: &agent,
                    key: Some(&event.key),
                };
                room.lifecycle(asker, &event, place.as_ref())
            })
            .await?;
        self.changed();
        Ok(enrolled)
    }
}
