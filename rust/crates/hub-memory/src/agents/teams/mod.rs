//! The teams of agents: the plan that the person approves, the processes of its members and what
//! each of them does.

mod catalog;
mod commands;
#[cfg(unix)]
mod dependencies;
pub mod launch;
mod leaders;
mod lines;
mod members;
mod plans;
mod recovery;
mod resident;
mod rules;
pub mod runtime;
pub mod service;
pub mod stopping;
mod unjoined;
mod view;
pub mod workspaces;

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::schema::Schema;
use hub_js::JsValue;
use serde_json::Value;
use tokio::sync::OnceCell;

pub use self::catalog::Catalog;
pub use self::leaders::{Closed, Continued, Which};
use self::lines::Lines;
use self::plans::Approval;
pub use self::recovery::{Recovered, Recovery};
pub use self::rules::Errand;
use self::rules::{Coordinator, DISABLED};
use self::runtime::Runtime;
use super::chat::Chat;
use super::room::{Asker, Room, field, id_of, named, open, refused};
use super::runtime::Workers;
use crate::caller::AgentContext;
use crate::error::Result;

/// Whether the order to work only through the hub is on.
pub type Priority = Arc<dyn Fn() -> bool + Send + Sync>;

type Later<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;

const READS: [&str; 2] = ["team_catalog", "team_status"];

fn schema(operation: &str) -> Option<&'static LazyLock<Schema>> {
    Some(match operation {
        "team_catalog" => &catalog::CATALOG,
        "team_prepare" => &plans::PREPARE,
        "team_launch" => &plans::LAUNCH,
        "team_status" => &plans::STATUS,
        "team_close" => &plans::CLOSE,
        "team_join" => &members::JOIN,
        "team_control" => &members::CONTROL,
        "team_answer" => &members::ANSWER,
        _ => return None,
    })
}

struct Inner {
    chat: Chat,
    runtime: Arc<Runtime>,
    catalog: Arc<dyn Catalog>,
    priority: Priority,
    /// Of what is asked for each member, apart from what its process tells.
    serial: Lines,
    /// The members that were free before their launch was written down, with their generation.
    unjoined: Mutex<HashMap<String, HashSet<String>>>,
    begun: OnceCell<()>,
}

#[derive(Clone)]
pub struct Teams(Arc<Inner>);

/// Of something that is not a refusal.
fn broken(_: impl std::error::Error) -> crate::Error {
    ContractError::internal().into()
}

impl Teams {
    pub fn new(
        chat: Chat,
        runtime: Arc<Runtime>,
        catalog: Arc<dyn Catalog>,
        priority: Priority,
    ) -> Self {
        let teams = Self(Arc::new(Inner {
            chat,
            runtime,
            catalog,
            priority,
            serial: Lines::default(),
            unjoined: Mutex::default(),
            begun: OnceCell::new(),
        }));
        teams.hear_unjoined();
        teams
    }

    fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Inner, &Room<'_, '_>) -> Result<T> + Send + 'static,
    ) -> Later<T> {
        let own = self.0.clone();
        Box::pin(async move {
            let chat = own.chat.clone();
            chat.read(move |room| work(&own, room)).await
        })
    }

    fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Inner, &Room<'_, '_>) -> Result<T> + Send + 'static,
    ) -> Later<T> {
        let own = self.0.clone();
        Box::pin(async move {
            let chat = own.chat.clone();
            chat.write(move |room| work(&own, room)).await
        })
    }

    /// The processes of its members, for whoever has something to tell them.
    pub fn workers(&self) -> Arc<dyn Workers> {
        self.0.runtime.clone()
    }

    pub(super) fn log(&self, line: &str) {
        self.0.chat.store.context.signals.log(line);
    }

    /// An operation that an agent asks for.
    pub async fn call(
        &self,
        operation: &str,
        raw: Option<&JsValue>,
        agent: Option<&AgentContext>,
    ) -> Result<JsValue> {
        let unknown = "Operación de equipo inexistente";
        let schema = schema(operation).ok_or_else(|| refused(404, unknown))?;
        let raw = raw.map_or_else(|| Value::Object(Default::default()), JsValue::to_serde);
        let input: Value = parse(schema, Some(&raw))?;
        let message = "Sólo los agentes pueden participar en equipos";
        let agent = agent.cloned().ok_or_else(|| refused(403, message))?;
        let key = input["session_key"].as_str().map(str::to_owned);
        let asks = agent.clone();
        let write = self.write(move |_, room| {
            let key = key.as_deref();
            let who = room.registered(Asker { agent: &asks, key })?;
            check(open(&who), "La sesión de colaboración está cerrada", 403)?;
            room.active(&id_of(&who))?;
            Ok((Coordinator::of(&who), named(&who)))
        });
        let (who, is_named) = write.await?;
        if !READS.contains(&operation) {
            check(self.0.runtime.is_enabled(), DISABLED, 403)?;
            let message = "Elegí tu propio nick con chat_set_nick antes de participar.";
            check(is_named, message, 409)?;
        }
        let (teams, operation) = (self.clone(), operation.to_owned());
        // Whoever asked may leave: what began is finished anyway.
        let done = tokio::spawn(async move { teams.run(&operation, input, who, agent).await });
        done.await.map_err(broken)?
    }

    async fn run(
        &self,
        operation: &str,
        input: Value,
        who: Coordinator,
        agent: AgentContext,
    ) -> Result<JsValue> {
        let of = |key: &str| field(&input, key);
        match operation {
            "team_catalog" => self.catalog(&who, input["repository_path"].as_str()).await,
            "team_status" => self.status(of("plan_id"), &who).await,
            "team_join" => self.join(of("invitation"), who, agent).await,
            "team_launch" => {
                let approval = Approval::Declared(of("human_instruction").to_owned());
                self.launch(of("plan_id"), of("digest"), approval, who)
                    .await
            }
            "team_close" => {
                self.close(of("plan_id"), of("digest"), of("reason"), who)
                    .await
            }
            "team_prepare" => self.prepare(input, who).await,
            "team_answer" => self.answer(input, who).await,
            "team_control" => self.control(input, who).await,
            _ => Err(ContractError::internal().into()),
        }
    }
}
