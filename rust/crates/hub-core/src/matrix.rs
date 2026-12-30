//! The matrix of the console: a row for each resource of the person, a column for each client.

use hub_contracts::core::{CliKind, PropagationState};
use hub_js::{JsString, JsValue, sort_compare};
use hub_memory::data::{js, object};
use hub_memory::error::Result;

use crate::policy::{Context, Resource, Shared};
use crate::store::{Sql, User};

pub fn hot_reload(cli_kind: &str) -> bool {
    CliKind::parse(cli_kind).is_some_and(CliKind::hot_reload)
}

/// How far a change got to a client.
fn propagation(context: &Context<'_>, hash: &str, exposed: bool) -> PropagationState {
    let agent = &context.agent;
    if agent.last_connected_at.is_none() && agent.last_listed_hash.is_none() {
        return PropagationState::Unknown;
    }
    if agent.last_listed_hash.as_deref() == Some(hash) {
        return PropagationState::AppliedLive;
    }
    let written = context.machine.last_snapshot_hash.as_deref() == Some(hash);
    match (hot_reload(&agent.cli_kind) || !written, exposed) {
        (true, _) => PropagationState::PendingSync,
        (false, true) => PropagationState::PendingRestart,
        (false, false) => PropagationState::AppliedStaleList,
    }
}

fn cell(context: &Context<'_>, hash: &str, resource: Resource<'_>) -> (JsString, JsValue) {
    let decision = context.decide(resource);
    let own = context.client_rule(resource).map(|state| state.as_str());
    let propagation = propagation(context, hash, decision.exposed);
    let cell = object([
        ("agent_id", js(context.agent.id.as_str())),
        ("exposed", js(decision.exposed)),
        ("source", js(decision.source)),
        ("detail", js(decision.detail)),
        ("own_rule", js(own)),
        ("propagation", js(propagation.as_str())),
    ]);
    (context.agent.id.as_str().into(), cell)
}

pub fn build(sql: &Sql<'_>, user: User) -> Result<JsValue> {
    let mut pairs = sql.agents_of_user(&user.id)?;
    pairs.sort_by(|(a, on), (b, other)| {
        sort_compare(&on.hostname, &other.hostname)
            .then_with(|| a.cli_kind.cmp(&b.cli_kind))
            .then_with(|| a.id.cmp(&b.id))
    });
    let shared = Shared::load(sql, user)?;
    let mut clients = Vec::new();
    for (agent, machine) in pairs {
        let context = Context::load(sql, &shared, agent, machine)?;
        let hash = context.snapshot().hash;
        clients.push((context, hash));
    }

    let row = |resource: Resource<'_>, label: &str, parent: Option<&str>, description: &str| {
        let cells = clients
            .iter()
            .map(|(context, hash)| cell(context, hash, resource));
        let rule = shared.user_rule(resource).map(|state| state.as_str());
        object([
            ("resource_type", js(resource.kind().as_str())),
            ("resource_id", js(resource.id())),
            ("slug", js(resource.slug())),
            ("label", js(label)),
            ("parent_id", js(parent)),
            ("description", js(description)),
            ("user_rule", js(rule)),
            ("cells", JsValue::Object(cells.collect())),
        ])
    };
    let mut rows = Vec::new();
    for (server, tools) in &shared.servers {
        let resource = Resource::Server(server);
        rows.push(row(
            resource,
            &server.display_name,
            None,
            &server.description,
        ));
        for tool in tools {
            let label = if tool.title.is_empty() {
                &tool.name
            } else {
                &tool.title
            };
            let resource = Resource::Tool(server, tool);
            rows.push(row(resource, label, Some(&server.id), &tool.description));
        }
    }
    for skill in &shared.skills {
        let resource = Resource::Skill(skill);
        rows.push(row(resource, &skill.display_name, None, &skill.description));
    }

    let agents = clients.iter().map(|(context, _)| {
        let (agent, machine) = (&context.agent, &context.machine);
        object([
            ("id", js(agent.id.as_str())),
            ("machine_id", js(machine.id.as_str())),
            ("machine_hostname", js(machine.hostname.as_str())),
            ("cli_kind", js(agent.cli_kind.as_str())),
            ("cli_version", js(agent.cli_version.as_str())),
            ("enabled", js(agent.enabled)),
            ("last_connected_at", js(agent.last_connected_at.clone())),
            ("drift_detected", js(agent.drift_detected)),
            ("drift_detail", js(agent.drift_detail.as_str())),
            ("hot_reload", js(hot_reload(&agent.cli_kind))),
        ])
    });
    Ok(object([
        ("user_id", js(shared.user.id.as_str())),
        ("agents", JsValue::Array(agents.collect())),
        ("rows", JsValue::Array(rows)),
    ]))
}
