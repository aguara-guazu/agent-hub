//! The tools of the shared projects, and what they offer to the rest of the memory.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::{id, instant};
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, any, boolean, number, object, one_of, string};
use hub_js::{JsValue, iso_string};
use serde_json::Value;

use crate::ai::AiConfig;
use crate::caller::{AgentContext, Caller};
use crate::data::{js, object as value, string as string_of};
use crate::error::Result;
use crate::jobs::Wake;
use crate::module::{Call, Module, Operation, Reply, Request, Response, Route};
use crate::projects::archive::is_archived;
use crate::projects::entities::FOLDER;
use crate::sharing::events::{Message, Page};
use crate::sharing::network::{Extension, SharedNetwork};
use crate::sharing::policy::{field, items, text_of};
use crate::sharing::projects::Book;
use crate::sharing::publications::{in_transaction, with_originals};
use crate::sharing::routes::{self, ROUTES};
use crate::sharing::services::Services;
use crate::sharing::{Claim, Forum, Shift, Turn};
use crate::sql::{exists, one, text, texts};
use crate::store::Store;

/// Until what the forum is told stops being shown.
const TOLD_MS: i64 = 86_400_000;
/// While set, what was restored has not been compared with the other copies.
const RECONCILE_PENDING: &str = "p2p-reconcile-pending";

static STATUS: LazyLock<Schema> = LazyLock::new(|| object(vec![("project_id", id())]).strict());
static JOIN: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("invitation", any().optional()),
        ("folder", FOLDER.clone()),
    ])
    .strict()
});
static PAUSE: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("project_id", id()), ("paused", boolean())]).strict());
static VERSION: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id()),
        ("event_id", string().min(64).max(64)),
    ])
    .strict()
});
static PUBLISH: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id()),
        ("entity_id", id()),
        ("key", string().max(1000).optional()),
    ])
    .strict()
});
static RESOLVE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id()),
        ("key", string().max(1000)),
        ("event_id", string().min(64).max(64)),
    ])
    .strict()
});
static SEND: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id()),
        ("text", string().trim().min(1).max(8000)),
        ("expires_at", instant()),
        ("to_member", string().min(64).max(64).optional()),
        ("to_agent", string().max(200).optional()),
        ("reply_to", string().min(64).max(64).optional()),
    ])
    .strict()
});
static READ: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id()),
        ("unread_only", boolean().default(false)),
        ("limit", number().int().min(1).max(200).default(50)),
        ("offset", number().int().min(0).default(0)),
    ])
    .strict()
});
static ACK: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id()),
        ("message_id", string().min(64).max(64)),
        ("state", one_of(&["read", "handled"])),
    ])
    .strict()
});
static CLAIM: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id()),
        ("key", string().min(1).max(200)),
    ])
    .strict()
});

const OPERATIONS: &[Operation] = &[
    Operation::read("shared_status").input(&STATUS).scoped(),
    Operation::write("shared_join").input(&JOIN),
    Operation::write("shared_pause").input(&PAUSE),
    Operation::read("shared_version").input(&VERSION).scoped(),
    Operation::write("publish_source").input(&PUBLISH),
    Operation::write("resolve_shared").input(&RESOLVE),
    Operation::write("send_message").input(&SEND),
    Operation::read("read_messages").input(&READ).scoped(),
    Operation::write("ack_message").input(&ACK),
    Operation::write("claim_work").input(&CLAIM),
];

fn input(call: &Call, name: &str) -> String {
    call.input[name].as_str().unwrap_or_default().to_owned()
}

fn optional(call: &Call, name: &str) -> Option<String> {
    call.input[name].as_str().map(str::to_owned)
}

fn whole(input: &Value, name: &str) -> usize {
    let number = input[name].as_f64().unwrap_or_default();
    number as usize
}

/// Only agents take part in the forum of a project.
fn require_agent(agent: Option<&AgentContext>) -> Result<()> {
    let known = agent.is_some_and(|agent| !agent.agent_id.is_empty());
    let message = "Sólo los agentes pueden participar en el foro del proyecto";
    Ok(check(known, message, 403)?)
}

fn status(book: &Book<'_, '_>, project: &str) -> Result<JsValue> {
    let found = book.get(project)?;
    let who = book.identity()?;
    let who = who.public();
    let identity = value([("id", js(who.id.as_str())), ("name", js(who.name.as_str()))]);
    Ok(value([
        ("project_id", js(project)),
        ("identity", identity),
        ("members", field(&found.policy, "members").clone()),
        ("conflict", found.conflict.map_or(JsValue::Null, js)),
        ("enabled", JsValue::Bool(found.enabled)),
        ("publications", book.publications(project)?),
        ("pending_sources", book.pending_sources(project)?),
        ("skill", js("hub-collaboration")),
    ]))
}

/// The messages of the agent; those it had not seen count as read from now on.
fn read_messages(
    book: &Book<'_, '_>,
    project: &str,
    agent: Option<&AgentContext>,
    page: Page,
) -> Result<JsValue> {
    let found = book.messages(project, agent, page)?;
    if let Some(agent) = agent {
        for message in items(&found, "items") {
            if text_of(message, "state") == "unread" {
                book.receipt(project, &text_of(message, "id"), "read", Some(agent))?;
            }
        }
    }
    Ok(found)
}

/// Joins a project from its invitation, as a tool or the console asks for it.
pub(crate) async fn accept(
    store: &Store,
    invitation: JsValue,
    folder: Option<String>,
    phrase: Option<String>,
    actor: String,
) -> Result<JsValue> {
    let imported = in_transaction(store, move |book| {
        let (folder, phrase) = (folder.as_deref(), phrase.as_deref());
        book.accept_invitation(&invitation, folder, phrase, &actor)
    })
    .await?;
    // A diverged chain fails after its mark is committed.
    let answer = imported.answer()?;
    store.changed();
    Ok(answer)
}

/// The module of the shared projects.
pub struct Sharing {
    store: Store,
    /// Absent where the module only answers its tools.
    services: Option<Services>,
}

impl Sharing {
    /// The module without its network.
    pub fn new(store: Store) -> Self {
        Self {
            store,
            services: None,
        }
    }

    /// The module with its network. `changes` moves when something a project publishes may have
    /// changed, and `extension` is what else rides its connections.
    pub fn connected(
        store: Store,
        changes: Arc<Wake>,
        extension: Option<Arc<dyn Extension>>,
    ) -> Self {
        let services = Services::new(store.clone(), changes, extension);
        Self {
            store,
            services: Some(services),
        }
    }

    pub fn network(&self) -> Option<&SharedNetwork> {
        self.services.as_ref().map(|services| &services.network)
    }

    async fn run(&self, call: Call) -> Result<JsValue> {
        let store = &self.store;
        let agent = call.caller.agent.clone();
        match call.operation.as_str() {
            "shared_status" => {
                let project = input(&call, "project_id");
                in_transaction(store, move |book| status(book, &project)).await
            }
            "shared_join" => self.join(call).await,
            "shared_pause" => {
                let Some(network) = self.network() else {
                    let message =
                        "La sincronización compartida no está disponible en este servicio";
                    return Err(ContractError::new(503, message).into());
                };
                let paused = call.input["paused"] == Value::Bool(true);
                network
                    .set_paused(&input(&call, "project_id"), paused)
                    .await
            }
            "shared_version" => {
                let (project, event) = (input(&call, "project_id"), input(&call, "event_id"));
                in_transaction(store, move |book| book.version(&project, &event)).await
            }
            "publish_source" => {
                let (project, entity) = (input(&call, "project_id"), input(&call, "entity_id"));
                let key = optional(&call, "key");
                with_originals(store, move |book, directory| {
                    let key = key.as_deref();
                    book.publish(directory, &project, &entity, key, agent.as_ref(), None)
                })
                .await
            }
            "resolve_shared" => {
                let (project, key) = (input(&call, "project_id"), input(&call, "key"));
                let event = input(&call, "event_id");
                let (answer, imported) = with_originals(store, move |book, directory| {
                    book.resolve(directory, &project, &key, &event, agent.as_ref())
                })
                .await?;
                if imported {
                    store.changed();
                }
                Ok(answer)
            }
            "send_message" => {
                require_agent(agent.as_ref())?;
                in_transaction(store, move |book| {
                    let to_member = optional(&call, "to_member");
                    let to_agent = optional(&call, "to_agent");
                    let reply_to = optional(&call, "reply_to");
                    let message = Message {
                        text: call.input["text"].as_str().unwrap_or_default(),
                        expires_at: call.input["expires_at"].as_str().unwrap_or_default(),
                        to_member: to_member.as_deref(),
                        to_agent: to_agent.as_deref(),
                        reply_to: reply_to.as_deref(),
                    };
                    book.message(&input(&call, "project_id"), message, agent.as_ref())
                })
                .await
            }
            "read_messages" => {
                let project = input(&call, "project_id");
                let page = Page {
                    offset: whole(&call.input, "offset"),
                    limit: whole(&call.input, "limit"),
                    unread_only: call.input["unread_only"].as_bool().unwrap_or_default(),
                };
                in_transaction(store, move |book| {
                    read_messages(book, &project, agent.as_ref(), page)
                })
                .await
            }
            "ack_message" => {
                require_agent(agent.as_ref())?;
                let (project, message) = (input(&call, "project_id"), input(&call, "message_id"));
                let state = input(&call, "state");
                in_transaction(store, move |book| {
                    book.receipt(&project, &message, &state, agent.as_ref())
                })
                .await
            }
            "claim_work" => {
                let (project, key) = (input(&call, "project_id"), input(&call, "key"));
                in_transaction(store, move |book| {
                    book.claim(&project, &key, agent.as_ref())
                })
                .await
            }
            _ => {
                let message = "Operación de proyecto compartido inexistente";
                Err(ContractError::new(404, message).into())
            }
        }
    }

    async fn join(&self, call: Call) -> Result<JsValue> {
        let message = "Aceptar una invitación compartida por MCP requiere la identidad del agente";
        check(call.caller.agent.is_some(), message, 403)?;
        let author = Caller::author(&call.caller);
        let folder = Some(input(&call, "folder"));
        let invitation = call.raw.as_ref().and_then(|raw| raw.get("invitation"));
        let invitation = invitation.cloned().unwrap_or(JsValue::Null);
        let answer = accept(&self.store, invitation, folder, None, author).await?;
        if let Some(network) = self.network() {
            network.memberships_changed().await;
        }
        Ok(answer)
    }

    /// What is added to the result of a read operation of an agent about a shared project with
    /// messages it has not seen. `raw` are the arguments of the call.
    pub async fn collaboration_notice(
        &self,
        operation: &str,
        raw: Option<&JsValue>,
        result: &JsValue,
        agent: Option<&AgentContext>,
    ) -> Result<Option<JsValue>> {
        let switches = &self.store.context.switches;
        let on = switches.collaboration()
            && switches.enabled(ModuleId::Sharing)
            && switches.enabled(ModuleId::Memory)
            && self.open();
        let Some(agent) = agent.filter(|_| on && operation != "read_messages") else {
            return Ok(None);
        };
        let operation = operation.to_owned();
        let (raw, result, agent) = (raw.cloned(), result.clone(), agent.clone());
        in_transaction(&self.store, move |book| {
            let asked = subject(book, &operation, raw.as_ref(), &result)?;
            let Some(project) = asked else {
                return Ok(None);
            };
            let shared = "SELECT id FROM shared_projects WHERE id=$1";
            if is_archived(book.sql, &project)?
                || !exists(book.sql, shared, &[project.as_str().into()])?
            {
                return Ok(None);
            }
            Ok(book.notice(&project, &agent).unwrap_or_default())
        })
        .await
    }
}

/// The only project a read was about.
fn subject(
    book: &Book<'_, '_>,
    operation: &str,
    raw: Option<&JsValue>,
    result: &JsValue,
) -> Result<Option<String>> {
    let argument = |name: &str| match raw.and_then(|raw| raw.get(name)) {
        Some(value @ JsValue::String(_)) => string_of(Some(value)),
        _ => None,
    };
    let id_of = |value: Option<&JsValue>| string_of(value.and_then(|value| value.get("id")));
    let is_project = |value: &JsValue| text_of(value, "kind") == "project";
    let mut project = argument("project_id").or_else(|| match operation {
        "context" => id_of(result.get("project")),
        "get_entity" => id_of(result.get("entity").filter(|entity| is_project(entity))),
        _ => None,
    });
    if project.is_none() && operation == "get_entity" {
        let linked: Vec<&JsValue> = items(result, "links")
            .iter()
            .filter(|link| text_of(link, "type") == "project")
            .filter_map(|link| link.get("entity").filter(|entity| is_project(entity)))
            .collect();
        if let [only] = linked[..] {
            project = id_of(Some(only));
        }
    }
    if project.as_deref().is_none_or(str::is_empty) {
        let mut entity = argument("entity_id").or_else(|| argument("collection_id"));
        let sources = [
            (
                "version_id",
                "SELECT entity_id FROM sources WHERE id IN(SELECT source_id FROM versions WHERE \
                 id=$1)",
            ),
            (
                "fragment_id",
                "SELECT s.entity_id FROM sources s JOIN versions v ON v.source_id=s.id JOIN \
                 fragments f ON f.version_id=v.id WHERE f.id=$1",
            ),
        ];
        for (name, query) in sources {
            if entity.as_deref().is_none_or(str::is_empty)
                && let Some(of) = argument(name)
            {
                let row = one(book.sql, query, &[of.into()])?;
                entity = row.map(|row| text(&row, "entity_id"));
            }
        }
        if operation == "get_task"
            && let Some(task) = argument("id")
        {
            let query = "SELECT project_id FROM tasks WHERE id=$1";
            let row = one(book.sql, query, &[task.into()])?;
            project = row.map(|row| text(&row, "project_id"));
        }
        if let Some(entity) = entity.filter(|entity| !entity.is_empty()) {
            let linked = book.sql.query(
                "SELECT to_id FROM links WHERE from_id=$1 AND type='project'",
                &[entity.into()],
            )?;
            if let [only] = texts(&linked, "to_id").as_slice() {
                project = Some(only.clone());
            }
        }
    }
    Ok(project.filter(|project| !project.is_empty()))
}

impl Module for Sharing {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async move { Ok(self.run(call).await?) })
    }

    fn notice<'a>(
        &'a self,
        operation: &'a str,
        raw: Option<&'a JsValue>,
        result: &'a JsValue,
        agent: Option<&'a AgentContext>,
    ) -> Reply<'a, Option<JsValue>> {
        Box::pin(async move {
            let notice = self.collaboration_notice(operation, raw, result, agent);
            Ok(notice.await?)
        })
    }

    fn routes(&self) -> &'static [Route] {
        match self.services {
            Some(_) => ROUTES,
            None => &[],
        }
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move {
            let Some(services) = &self.services else {
                return Err(ContractError::internal());
            };
            Ok(routes::handle(&self.store, services, route, request).await?)
        })
    }

    fn prepare(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            if let Some(services) = &self.services {
                services.keep();
            }
            Ok(())
        })
    }

    fn tidy(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            if let Some(services) = &self.services {
                // A hint that cannot be evaluated now is replayed by the next one.
                let _ = services.hints.sweep().await;
            }
            Ok(())
        })
    }

    fn pause(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            if let Some(services) = &self.services {
                services.pause().await;
            }
            Ok(())
        })
    }

    fn resume(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            if let Some(services) = &self.services {
                services.resume().await;
            }
            Ok(())
        })
    }

    fn modules_changed(&self, changed: ModuleId) -> Reply<'_, ()> {
        Box::pin(async move {
            if let Some(services) = &self.services {
                services.modules_changed(changed).await?;
            }
            Ok(())
        })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            if let Some(services) = &self.services {
                // The peers notice by themselves that nobody answers.
                let _ = tokio::time::timeout(CLOSE_LIMIT, services.close()).await;
            }
            Ok(())
        })
    }
}

/// How long the peers are waited for when the hub closes.
const CLOSE_LIMIT: Duration = Duration::from_secs(3);

impl Forum for Sharing {
    fn open(&self) -> bool {
        match self.store.context.vault.read(RECONCILE_PENDING) {
            Ok(None) => true,
            Ok(Some(pending)) => !crate::data::truthy(Some(pending.expose())),
            Err(_) => false,
        }
    }

    fn tell<'a>(
        &'a self,
        project: &'a str,
        said: String,
        agent: &'a AgentContext,
    ) -> Reply<'a, ()> {
        Box::pin(async move {
            let (project, agent) = (project.to_owned(), agent.clone());
            in_transaction(&self.store, move |book| {
                let until = book.now_ms.saturating_add(TOLD_MS);
                let until = iso_string(until).unwrap_or_default();
                let message = Message {
                    text: &said,
                    expires_at: &until,
                    to_member: None,
                    to_agent: None,
                    reply_to: None,
                };
                book.message(&project, message, Some(&agent)).map(|_| ())
            })
            .await?;
            Ok(())
        })
    }
}

impl Shift for Sharing {
    fn turn<'a>(&'a self, version: &'a str, config: &'a AiConfig) -> Reply<'a, Turn> {
        Box::pin(async move {
            if !self.store.context.switches.enabled(ModuleId::Sharing)
                || config.extraction == "disabled"
            {
                return Ok(Turn::Ours(Vec::new()));
            }
            let (version, config) = (version.to_owned(), config.clone());
            let turn = with_originals(&self.store, move |book, directory| {
                book.turn(directory, &version, &config)
            });
            Ok(turn.await?)
        })
    }

    fn publish(&self, claims: Vec<Claim>) -> Reply<'_, ()> {
        Box::pin(async move {
            for claim in claims {
                with_originals(&self.store, move |book, directory| {
                    book.publish_extraction(directory, &claim).map(|_| ())
                })
                .await?;
            }
            Ok(())
        })
    }
}
