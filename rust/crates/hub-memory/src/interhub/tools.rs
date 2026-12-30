//! `interhub/tools.ts`: the tools of the channels between hubs, and the module that serves them with
//! the routes of the console. A tool always acts as the session of the agent that calls it.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, object, one_of, string};
use hub_js::JsValue;
use serde_json::Value;

use super::routes::{self, ROUTES};
use super::services::Caller;
use super::transport::Interhub;
use crate::agents::runtime::Neighbours;
use crate::data::{Data, object as value, string as string_of};
use crate::error::Result;
use crate::module::{Call, Module, Operation, Reply, Request, Response, Route};
use crate::sharing::policy::{items, text_of};

const ROLE: &[&str] = &["owner", "maintainer", "reader"];

fn session_key() -> (&'static str, Schema) {
    ("session_key", string().min(32).max(200).optional())
}

fn keyed(fields: Vec<(&'static str, Schema)>) -> Schema {
    let mut all = vec![session_key()];
    all.extend(fields);
    object(all).strict()
}

static ASSIGN: LazyLock<Schema> =
    LazyLock::new(|| keyed(vec![("channel_id", id()), ("project_id", id())]));
static CREATE: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("name", string().trim().min(1).max(200)),
        ("project_id", id().optional()),
        ("role", one_of(ROLE).optional()),
    ])
});
// Length bounds only: a wrong code fails like a revoked one.
static JOIN: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("code", string().trim().min(1).max(200)),
        ("project_id", id().optional()),
    ])
});
static CODE: LazyLock<Schema> = LazyLock::new(|| {
    let fields = keyed(vec![
        ("channel_id", id()),
        ("action", one_of(&["regenerate", "revoke"])),
        ("role", one_of(ROLE).optional()),
    ]);
    fields.refine_at(
        "role",
        |value| Ok(value["action"] == "regenerate" || value.get("role").is_none()),
        "revoke no acepta role",
    )
});
static AGENT: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("channel_id", id()),
        ("session_id", string().min(8).max(200)),
    ])
});
static HUBS: LazyLock<Schema> = LazyLock::new(|| keyed(vec![("channel_id", id())]));
static ESCALATE: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("channel_id", id()),
        ("thread_id", id()),
        ("question_message_id", id()),
    ])
});
static RESOLVE: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("channel_id", id()),
        ("thread_id", id()),
        ("escalation_id", id()),
    ])
});

// Validated here and not by the registry: a caller that is not an agent is refused first.
const OPERATIONS: &[Operation] = &[
    Operation::write("chat_interhub_assign_project"),
    Operation::write("chat_interhub_create"),
    Operation::write("chat_interhub_join"),
    Operation::write("chat_interhub_code"),
    Operation::write("chat_interhub_add_local_agent"),
    Operation::write("chat_interhub_remove_local_agent"),
    Operation::read("chat_interhub_hubs"),
    Operation::write("chat_interhub_escalate"),
    Operation::write("chat_interhub_resolve_escalation"),
];

fn schema(operation: &str) -> Option<&'static Schema> {
    Some(match operation {
        "chat_interhub_assign_project" => &ASSIGN,
        "chat_interhub_create" => &CREATE,
        "chat_interhub_join" => &JOIN,
        "chat_interhub_code" => &CODE,
        "chat_interhub_add_local_agent" | "chat_interhub_remove_local_agent" => &AGENT,
        "chat_interhub_hubs" => &HUBS,
        "chat_interhub_escalate" => &ESCALATE,
        "chat_interhub_resolve_escalation" => &RESOLVE,
        _ => return None,
    })
}

fn flag(value: &JsValue, name: &str) -> bool {
    value.get(name) == Some(&JsValue::Bool(true))
}

impl Interhub {
    async fn run(&self, call: Call) -> Result<JsValue> {
        let operation = call.operation.as_str();
        let Some(schema) = schema(operation) else {
            let message = "Operación de canal entre hubs inexistente";
            return Err(ContractError::new(404, message).into());
        };
        let message = "Los canales entre hubs se manejan desde la terminal de un agente; la \
                       persona los ve en la UI.";
        let Some(agent) = call.caller.agent.as_ref() else {
            return Err(ContractError::new(403, message).into());
        };
        let raw = match &call.raw {
            None | Some(JsValue::Null) => Value::Object(serde_json::Map::new()),
            Some(raw) => raw.to_serde(),
        };
        let input: Value = parse(schema, Some(&raw))?;
        let given = |name: &str| input[name].as_str().unwrap_or_default();
        let optional = |name: &str| input[name].as_str();
        let who = self
            .replica
            .chat
            .asker(agent, optional("session_key"))
            .await?;
        let filled = |name: &str| who.text(name).filter(|value| !value.is_empty());
        let caller = Caller {
            id: filled("id").unwrap_or_default().to_owned(),
            channel_id: filled("channel_id").unwrap_or_default().to_owned(),
            name: filled("nickname")
                .or_else(|| filled("label"))
                .unwrap_or_default()
                .to_owned(),
        };
        let channel = given("channel_id");
        let answer = match operation {
            "chat_interhub_assign_project" => {
                self.assign_project(&caller, channel, given("project_id"))
                    .await?
            }
            "chat_interhub_create" => {
                let (project, role) = (optional("project_id"), optional("role"));
                self.create_channel(&caller, given("name"), project, role)
                    .await?
            }
            "chat_interhub_join" => {
                let project = optional("project_id");
                self.join_channel(&caller, given("code"), project).await?
            }
            "chat_interhub_code" => {
                let regenerate = given("action") == "regenerate";
                self.rotate_code(&caller, channel, regenerate, optional("role"))
                    .await?
            }
            "chat_interhub_add_local_agent" => {
                self.local_agent(&caller, channel, given("session_id"), true)
                    .await?
            }
            "chat_interhub_remove_local_agent" => {
                self.local_agent(&caller, channel, given("session_id"), false)
                    .await?
            }
            "chat_interhub_hubs" => return self.hubs(&caller, channel).await,
            "chat_interhub_escalate" => {
                let (thread, message) = (given("thread_id"), given("question_message_id"));
                self.escalate(&caller, channel, thread, message).await?
            }
            _ => {
                let (thread, escalation) = (given("thread_id"), given("escalation_id"));
                self.resolve_escalation(&caller, channel, thread, escalation)
                    .await?
            }
        };
        self.replica.chat.changed();
        Ok(answer)
    }

    /// The roster as one of its members sees it, with what only the leader of this hub is told.
    async fn hubs(&self, caller: &Caller, channel: &str) -> Result<JsValue> {
        let roster = self.roster(channel, None).await?;
        let mine = |hub: &JsValue| {
            flag(hub, "is_local")
                && items(hub, "agents")
                    .iter()
                    .any(|agent| text_of(agent, "id") == caller.id)
        };
        let roster = roster.filter(|roster| items(roster, "hubs").iter().any(mine));
        check(
            roster.is_some(),
            "No sos parte de ese canal entre hubs.",
            403,
        )?;
        let leads = roster.as_ref().is_some_and(|roster| {
            items(roster, "hubs").iter().any(|hub| {
                flag(hub, "is_local")
                    && string_of(hub.get("leader_id")).as_deref() == Some(caller.id.as_str())
            })
        });
        let orphan = match leads {
            true => self
                .list_orphans()
                .await?
                .into_iter()
                .find(|orphan| text_of(orphan, "channel_id") == channel),
            false => None,
        };
        let mut answer = Data::new(roster.as_ref());
        let pending = self.pending_escalations(channel).await?;
        answer.assign(&value([("pending_escalations", pending)]));
        if let Some(candidates) = orphan.as_ref().and_then(|orphan| orphan.get("candidates")) {
            answer.assign(&value([("project_candidates", candidates.clone())]));
        }
        Ok(answer.into_value())
    }
}

impl Module for Interhub {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async move { Ok(self.run(call).await?) })
    }

    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(routes::handle(self, route, request).await?) })
    }

    /// The first read already sees the channels that the start repairs.
    fn prepare(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            self.ready().await;
            Ok(())
        })
    }
}

impl Neighbours for Interhub {
    fn sweep(&self) -> Reply<'_, ()> {
        Box::pin(async move {
            self.sweep_escalations().await?;
            Ok(())
        })
    }
}
