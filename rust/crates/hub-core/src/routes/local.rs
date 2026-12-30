//! What the desktop shows of this computer.

use std::collections::HashMap;

use hub_js::JsValue;
use hub_memory::data::{Data, js, object, string};
use hub_memory::error::{Error, Result};
use hub_memory::{Request, Response};

use super::{Endpoint, as_user, ok, quick};
use crate::hub::Hub;
use crate::matrix;
use crate::policy::Snapshot;
use crate::restart::Pending;
use crate::store::{Agent, Sql, User};
use crate::views;

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/health", health),
    quick("GET", "/api/local/overview", overview),
    quick("GET", "/api/local/pending-restarts", pending_restarts),
];

/// For the desktop, that waits for it to answer, and for its interface.
fn health(hub: &Hub, _: &Request) -> Result<Response> {
    const CLOSED: [&str; 2] = ["restart_required", "database_admission_closed"];
    if let Err(Error::Store(error)) = hub.memory.check_admission()
        && let Some(code) = error.code().filter(|code| CLOSED.contains(&code.as_str()))
    {
        let state = [("status", js("restart_required")), ("code", js(code))];
        return Ok(Response::json(503, object(state)));
    }
    let warnings = JsValue::Array(hub.memory.restore_warnings()?);
    ok(object([
        ("status", js("ok")),
        ("service", js("agenthub-control-plane")),
        ("warnings", warnings.clone()),
        ("restore_warnings", warnings),
    ]))
}

fn count(snapshot: &Snapshot, name: &str) -> usize {
    match snapshot.body.get(name) {
        Some(JsValue::Array(items)) => items.len(),
        _ => 0,
    }
}

/// What the client loads outside the hub, with the server or skill of the catalog of that name.
fn unmanaged(sql: &Sql<'_>, user: &User, agent: &Agent) -> Result<JsValue> {
    let Some(report) = &agent.unmanaged else {
        return Ok(JsValue::Null);
    };
    let servers = sql.servers_of_user(&user.id)?.into_iter();
    let servers: HashMap<_, _> = servers.map(|server| (server.slug, server.id)).collect();
    let skills = sql.skills_of_user(&user.id)?.into_iter();
    let skills: HashMap<_, _> = skills.map(|skill| (skill.slug, skill.id)).collect();
    let mut shown = Data::new(Some(report));
    let lists = [
        ("servers", "name", "catalog_server_id", servers),
        ("skills", "slug", "catalog_skill_id", skills),
    ];
    for (list, name, id, known) in lists {
        let Some(JsValue::Array(items)) = report.get(list) else {
            continue;
        };
        let with_id = items.iter().map(|item| {
            let found = string(item.get(name)).and_then(|name| known.get(&name).cloned());
            let mut item = Data::new(Some(item));
            item.set(id, found);
            item.into_value()
        });
        let with_id = JsValue::Array(with_id.collect());
        shown.put(list.into(), with_id);
    }
    Ok(shown.into_value())
}

fn overview(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let mut clients = Vec::new();
        for (agent, machine) in sql.agents_of_user(&user.id)? {
            let sync = sql.client_sync(&agent.id)?;
            let snapshot = Snapshot::of(sql, agent.clone())?;
            let pending = Pending::of(sql, &agent, &snapshot)?;
            let (synced, synced_at) = sync.unzip();
            let synchronized = !agent.drift_detected && synced.as_ref() == Some(&snapshot.hash);
            let mut client = views::agent(&agent, &machine);
            client.set("config_path", agent.config_path.as_str());
            client.set("synced_at", synced_at);
            client.set("synchronized", synchronized);
            client.set("server_count", count(&snapshot, "servers"));
            client.set("skill_count", count(&snapshot, "skills"));
            client.set("restart_pending", pending.is_some());
            let changes = pending.and_then(|pending| pending.changes);
            client.put("pending".into(), changes.unwrap_or(JsValue::Null));
            client.put("unmanaged".into(), unmanaged(sql, &user, &agent)?);
            clients.push(client.into_value());
        }
        let matrix = matrix::build(sql, user)?;
        ok(object([
            ("hostname", js(hub.config.hostname.as_str())),
            ("clients", JsValue::Array(clients)),
            ("rows", matrix.get("rows").cloned().unwrap_or(JsValue::Null)),
        ]))
    })
}

fn pending_restarts(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let mut shown = Vec::new();
        for (agent, machine) in sql.agents_of_user(&user.id)? {
            // Only one that listed something can have something pending.
            if agent.last_listed_hash.is_none() {
                continue;
            }
            let current = Snapshot::of(sql, agent.clone())?;
            if let Some(pending) = Pending::of(sql, &agent, &current)? {
                shown.push(pending.view(&agent, &machine, &current));
            }
        }
        ok(JsValue::Array(shown))
    })
}
