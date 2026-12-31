//! The routes of the hub itself. Those of the memory are its own.

mod audit;
mod catalog;
mod local;
mod machines;
mod oauth;
mod people;
mod policy;
mod settings;
mod skills;
mod sync;

use std::pin::Pin;
use std::sync::Arc;

use hub_contracts::ContractError;
use hub_contracts::modules::{ensure_enabled, route_modules};
use hub_js::JsValue;
use hub_memory::error::Result;
use hub_memory::registry::disabled;
use hub_memory::{Body, Request, Response, Switches};

use crate::hub::Hub;
use crate::input::refuse;
use crate::session;
use crate::store::{Agent, Machine, Sql, User};
pub use hub_memory::error::refusal;
pub(crate) use oauth::Pending;

pub type Answer = Pin<Box<dyn Future<Output = Result<Response>> + Send>>;

pub enum Handler {
    /// Only works with the database.
    Quick(fn(&Hub, &Request) -> Result<Response>),
    /// The same, with a body that is an archive.
    Archive(fn(&Hub, &Request, &[u8]) -> Result<Response>),
    /// Waits for something else.
    Slow(fn(Arc<Hub>, Request) -> Answer),
}

pub struct Endpoint {
    pub method: &'static str,
    /// Template with `:name` parameters.
    pub path: &'static str,
    /// Bytes of the body; `None` is the limit of the server.
    pub body_limit: Option<usize>,
    pub handler: Handler,
}

impl Endpoint {
    pub fn takes_archives(&self) -> bool {
        matches!(self.handler, Handler::Archive(_))
    }
}

const fn quick(
    method: &'static str,
    path: &'static str,
    handler: fn(&Hub, &Request) -> Result<Response>,
) -> Endpoint {
    Endpoint {
        method,
        path,
        body_limit: None,
        handler: Handler::Quick(handler),
    }
}

const fn slow(
    method: &'static str,
    path: &'static str,
    handler: fn(Arc<Hub>, Request) -> Answer,
) -> Endpoint {
    Endpoint {
        method,
        path,
        body_limit: None,
        handler: Handler::Slow(handler),
    }
}

pub const ENDPOINTS: [&[Endpoint]; 10] = [
    people::ENDPOINTS,
    machines::ENDPOINTS,
    catalog::ENDPOINTS,
    oauth::ENDPOINTS,
    skills::ENDPOINTS,
    policy::ENDPOINTS,
    sync::ENDPOINTS,
    audit::ENDPOINTS,
    local::ENDPOINTS,
    settings::ENDPOINTS,
];

/// `archive` is the body of the routes that take one.
pub async fn answer(
    hub: Arc<Hub>,
    endpoint: &'static Endpoint,
    request: Request,
    archive: Vec<u8>,
) -> Result<Response> {
    let required = route_modules(endpoint.path);
    if let Err(off) = ensure_enabled(&required, |module| hub.store.enabled(module)) {
        // Nobody unknown learns which modules are off. The browser that comes back has no session.
        if endpoint.path != oauth::CALLBACK {
            let known = |sql: &Sql<'_>| session::user_or_daemon(sql, &hub.signer, &request);
            hub.store.work(known)?;
        }
        return Ok(disabled(off.module, off.error));
    }
    let work = move || match endpoint.handler {
        Handler::Quick(handler) => handler(&hub, &request).map(Ok),
        Handler::Archive(handler) => handler(&hub, &request, &archive).map(Ok),
        Handler::Slow(handler) => Ok(Err(handler(hub, request))),
    };
    let done = tokio::task::spawn_blocking(work).await;
    match done.map_err(|_| ContractError::internal())?? {
        Ok(response) => Ok(response),
        Err(slow) => slow.await,
    }
}

fn ok(value: JsValue) -> Result<Response> {
    Ok(Response::json(200, value))
}

fn empty(status: u16) -> Response {
    Response {
        status,
        headers: Vec::new(),
        body: Body::Empty,
    }
}

fn done() -> Result<Response> {
    Ok(empty(204))
}

fn id(request: &Request) -> &str {
    request.param("id").unwrap_or_default()
}

/// Work on behalf of the person of the session.
fn as_user(
    hub: &Hub,
    request: &Request,
    work: impl FnOnce(&Sql<'_>, User) -> Result<Response>,
) -> Result<Response> {
    hub.store.work(|sql| {
        let user = session::user(sql, &hub.signer, request)?;
        work(sql, user)
    })
}

fn as_admin(
    hub: &Hub,
    request: &Request,
    work: impl FnOnce(&Sql<'_>, User) -> Result<Response>,
) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        if !user.is_admin() {
            return refuse(403, "hace falta rol admin u owner");
        }
        work(sql, user)
    })
}

/// A client of the person, or of someone in the organization when the person administers it.
fn owned_agent(sql: &Sql<'_>, user: &User, id: &str) -> Result<(Agent, Machine)> {
    let Some(agent) = sql.agent(id)? else {
        return refuse(404, "agente inexistente");
    };
    let machine = sql.machine(&agent.machine_id)?;
    let owner = match &machine {
        Some(machine) => sql.user(&machine.user_id)?,
        None => None,
    };
    let allowed = owner.is_some_and(|owner| {
        owner.id == user.id || (user.is_admin() && owner.organization_id == user.organization_id)
    });
    match machine {
        Some(machine) if allowed => Ok((agent, machine)),
        _ => refuse(403, "el agente no es tuyo"),
    }
}
