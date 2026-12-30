//! What each client may use, and the rules of the person.

use hub_contracts::ContractError;
use hub_contracts::core::{ResourceType, RuleState};
use hub_js::utf16_len;
use hub_memory::data::{js, object};
use hub_memory::error::Result;
use hub_memory::{Request, Response};

use super::{Endpoint, as_user, done, empty, ok, owned_agent, quick};
use crate::events::Scope;
use crate::hub::Hub;
use crate::input::{body, flag, invalid, only, optional, query, refuse, required};
use crate::ledger::{self, Actor, Entry};
use crate::policy::{Context, Decision, Resource, Shared, Snapshot};
use crate::store::{NewRule, Sql, User};
use crate::{matrix, session};

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/api/policy/matrix", show),
    quick("GET", "/api/policy/explain", explain),
    quick("GET", "/api/policy/snapshot/:agentId", snapshot),
    quick("PUT", "/api/policy/rules", set_rule),
];

fn show(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let target = match query(request, "user_id").filter(|id| *id != user.id) {
            None => user,
            Some(_) if !user.is_admin() => {
                return refuse(403, "solo un admin puede ver la matriz de otra persona");
            }
            Some(id) => {
                let ours = |target: &User| target.organization_id == user.organization_id;
                match sql.user(&id)?.filter(ours) {
                    Some(target) => target,
                    None => return refuse(404, "usuario inexistente"),
                }
            }
        };
        ok(matrix::build(sql, target)?)
    })
}

/// Does `then` with a resource of the catalog of the person. `None` when it is not there.
fn find<T>(
    sql: &Sql<'_>,
    user: &str,
    kind: ResourceType,
    id: &str,
    then: impl FnOnce(Resource<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let tool = match kind {
        ResourceType::Skill => {
            let skill = sql.skill(id)?.filter(|skill| skill.user_id == user);
            return skill.map(|skill| then(Resource::Skill(&skill))).transpose();
        }
        ResourceType::McpServer => None,
        ResourceType::McpTool => match sql.tool(id)? {
            None => return Ok(None),
            tool => tool,
        },
    };
    let server = sql.server(tool.as_ref().map_or(id, |tool| &tool.server_id))?;
    let server = server.filter(|server| server.user_id == user);
    let then = |server| match &tool {
        Some(tool) => then(Resource::Tool(&server, tool)),
        None => then(Resource::Server(&server)),
    };
    server.map(then).transpose()
}

fn explain(hub: &Hub, request: &Request) -> Result<Response> {
    hub.store.work(|sql| {
        let user = session::user_or_daemon(sql, &hub.signer, request)?;
        let asked = ["agent_id", "resource_type", "resource_id"].map(|name| query(request, name));
        let [Some(agent), Some(kind), Some(id)] = asked else {
            return invalid("faltan agent_id, resource_type o resource_id");
        };
        let (agent, machine) = owned_agent(sql, &user, &agent)?;
        let kind = ResourceType::parse(&kind).unwrap_or(ResourceType::McpTool);
        let owner = sql.user(&machine.user_id)?;
        let shared = Shared::load(sql, owner.ok_or_else(ContractError::internal)?)?;
        let owner = machine.user_id.clone();
        let context = Context::load(sql, &shared, agent, machine)?;
        let decide = |resource: Resource<'_>| Ok(context.decide(resource));
        let decision = find(sql, &owner, kind, &id, decide)?
            .unwrap_or_else(|| Decision::off("not_found", "el recurso no existe"));
        ok(object([
            ("exposed", js(decision.exposed)),
            ("source", js(decision.source)),
            ("detail", js(decision.detail)),
        ]))
    })
}

fn snapshot(hub: &Hub, request: &Request) -> Result<Response> {
    hub.store.work(|sql| {
        let user = session::user_or_daemon(sql, &hub.signer, request)?;
        let id = request.param("agentId").unwrap_or_default();
        let (agent, _) = owned_agent(sql, &user, id)?;
        let snapshot = Snapshot::of(sql, agent)?;
        if query(request, "known_hash").as_deref() == Some(&snapshot.hash) {
            return Ok(empty(304));
        }
        // Kept so that what the client listed can be compared later with what is current.
        let payload = snapshot.payload();
        sql.store_snapshot(id, &snapshot.hash, &payload)?;
        ok(payload)
    })
}

fn set_rule(hub: &Hub, request: &Request) -> Result<Response> {
    const FIELDS: [&str; 7] = [
        "scope",
        "scope_id",
        "resource_type",
        "resource_id",
        "state",
        "reason",
        "reset_clients",
    ];
    as_user(hub, request, |sql, user| {
        let body = body(request)?;
        only(&body, &FIELDS)?;
        let scope = required(&body, "scope")?;
        if !["user", "client"].contains(&scope.as_str()) {
            return invalid("scope invalido");
        }
        let scope_id = optional(&body, "scope_id")?;
        let Some(kind) = ResourceType::parse(&required(&body, "resource_type")?) else {
            return invalid("resource_type invalido");
        };
        let resource_id = required(&body, "resource_id")?;
        let Some(state) = RuleState::parse(&required(&body, "state")?) else {
            return invalid("state invalido");
        };
        let reason = optional(&body, "reason")?;
        if utf16_len(&reason) > 500 {
            return invalid("reason demasiado largo");
        }
        let for_client = scope == "client";
        let agent = match for_client {
            true => Some(owned_agent(sql, &user, &scope_id)?.0.id),
            false if !scope_id.is_empty() && scope_id != user.id => {
                return refuse(403, "no se puede escribir la politica de otra persona");
            }
            false => None,
        };
        let slug = |resource: Resource<'_>| Ok(resource.slug());
        let Some(slug) = find(sql, &user.id, kind, &resource_id, slug)? else {
            return refuse(
                404,
                match kind {
                    ResourceType::McpServer => "el MCP server no existe",
                    ResourceType::Skill => "la skill no existe",
                    ResourceType::McpTool => "la herramienta no existe",
                },
            );
        };
        if !for_client && flag(&body, "reset_clients") == Some(true) {
            sql.reset_client_rules(&user.id, kind, &resource_id)?;
        }
        sql.set_rule(NewRule {
            user_id: &user.id,
            agent_id: agent.as_deref(),
            resource_type: kind,
            resource_id: &resource_id,
            state,
            reason: &reason,
        })?;
        let label = if for_client {
            "este cliente"
        } else {
            "todos mis clientes"
        };
        let detail = object([
            ("scope", js(scope)),
            ("scope_label", js(label)),
            ("scope_id", js(scope_id)),
            ("resource_slug", js(slug)),
            ("state", js(state.as_str())),
            ("reason", js(reason)),
        ]);
        let entry = Entry {
            organization_id: &user.organization_id,
            actor: Actor::User(&user),
            action: "policy.rule.set",
            target: (kind.as_str(), &resource_id),
            detail,
        };
        ledger::record(sql, entry)?;
        match agent {
            Some(agent) => sql.policy_changed(Scope::Agent, &agent)?,
            None => sql.policy_changed(Scope::User, &user.id)?,
        }
        done()
    })
}
