//! How the routes show what is stored.

use std::collections::HashMap;

use hub_contracts::core::ServerAuth;
use hub_js::JsValue;
use hub_mcp::oauth::OAuthStore;
use hub_memory::data::{Data, js, object};
use hub_memory::error::Result;

use crate::matrix::hot_reload;
use crate::store::{
    Agent, AuditEvent, ClientAccount, Machine, Membership, Server, Skill, Sql, Squad, Tool,
    ToolCall, User,
};

pub fn list(items: impl IntoIterator<Item = JsValue>) -> JsValue {
    JsValue::Array(items.into_iter().collect())
}

fn current(membership: &Membership, now: i64) -> bool {
    let at = |text: &Option<String>| text.as_deref().map(hub_js::parse_date);
    at(&membership.valid_from).is_none_or(|from| from.is_some_and(|from| from <= now))
        && at(&membership.valid_to).is_none_or(|to| to.is_some_and(|to| to >= now))
}

fn now() -> i64 {
    hub_js::parse_date(&hub_contracts::core::now_iso()).unwrap_or_default()
}

pub fn users(sql: &Sql<'_>, users: &[User]) -> Result<Vec<JsValue>> {
    let now = now();
    let ids: Vec<&str> = users.iter().map(|user| user.id.as_str()).collect();
    let mut squads: HashMap<String, Vec<(Squad, &str)>> = HashMap::new();
    for membership in sql.memberships_of_users(&ids)? {
        if !current(&membership, now) {
            continue;
        }
        if let Some(squad) = sql.squad(&membership.squad_id)? {
            let of_user = squads.entry(membership.user_id).or_default();
            of_user.push((squad, membership.role.as_str()));
        }
    }
    let mut shown = Vec::new();
    for user in users {
        let mut squads = squads.remove(&user.id).unwrap_or_default();
        squads.sort_by(|(a, _), (b, _)| a.slug.cmp(&b.slug));
        let squads = squads.iter().map(|(squad, role)| {
            object([
                ("id", js(squad.id.as_str())),
                ("slug", js(squad.slug.as_str())),
                ("name", js(squad.name.as_str())),
                ("role", js(*role)),
            ])
        });
        let organization = sql.organization(&user.organization_id)?;
        let organization = organization.map(|organization| organization.name);
        shown.push(object([
            ("id", js(user.id.as_str())),
            ("email", js(user.email.as_str())),
            ("full_name", js(user.full_name.as_str())),
            ("org_role", js(user.org_role.as_str())),
            ("is_active", js(user.is_active)),
            ("squads", list(squads)),
            ("organization", js(organization.unwrap_or_default())),
        ]));
    }
    Ok(shown)
}

pub fn user(sql: &Sql<'_>, user: &User) -> Result<JsValue> {
    let shown = users(sql, std::slice::from_ref(user))?;
    Ok(shown.into_iter().next().unwrap_or(JsValue::Null))
}

pub fn squad(sql: &Sql<'_>, squad: &Squad) -> Result<JsValue> {
    let now = now();
    let members = sql.memberships_of_squad(&squad.id)?;
    let members = members.iter().filter(|member| current(member, now)).count();
    Ok(object([
        ("id", js(squad.id.as_str())),
        ("slug", js(squad.slug.as_str())),
        ("name", js(squad.name.as_str())),
        ("client_account_id", js(squad.client_account_id.clone())),
        ("member_count", js(members)),
    ]))
}

pub fn client_account(account: &ClientAccount) -> JsValue {
    object([
        ("id", js(account.id.as_str())),
        ("slug", js(account.slug.as_str())),
        ("name", js(account.name.as_str())),
    ])
}

fn tool(tool: &Tool) -> JsValue {
    object([
        ("id", js(tool.id.as_str())),
        ("name", js(tool.name.as_str())),
        ("exposed_name", js(tool.exposed_name.as_str())),
        ("title", js(tool.title.as_str())),
        ("description", js(tool.description.as_str())),
        ("quarantined", js(tool.quarantined)),
        ("quarantine_reason", js(tool.quarantine_reason.as_str())),
    ])
}

/// Says whether there is an authorized account; the credentials never leave their file.
pub fn server(sql: &Sql<'_>, oauth: &OAuthStore, server: &Server) -> Result<JsValue> {
    let uses = server.auth == ServerAuth::Oauth;
    let status = match (uses, uses && oauth.has_tokens(&server.id).unwrap_or(false)) {
        (false, _) => "none",
        (true, true) => "authorized",
        (true, false) => "required",
    };
    let own_client = uses && oauth.has_client(&server.id).unwrap_or(false);
    let tools = sql.tools_of_server(&server.id)?;
    Ok(object([
        ("id", js(server.id.as_str())),
        ("slug", js(server.slug.as_str())),
        ("display_name", js(server.display_name.as_str())),
        ("description", js(server.description.as_str())),
        ("transport", js(server.transport.as_str())),
        ("command", js(server.command.as_str())),
        ("args", server.args.clone()),
        ("env", server.env.clone()),
        ("cwd", js(server.cwd.as_str())),
        ("url", js(server.url.as_str())),
        ("headers", server.headers.clone()),
        ("secret_refs", server.secret_refs.clone()),
        ("requires_host_access", js(server.requires_host_access)),
        ("container_image", js(server.container_image.as_str())),
        ("allow_hosts", server.allow_hosts.clone()),
        ("allow_ports", server.allow_ports.clone()),
        ("read_mounts", server.read_mounts.clone()),
        ("write_mounts", server.write_mounts.clone()),
        ("definition_hash", js(server.definition_hash.as_str())),
        ("last_probe_error", js(server.last_probe_error.as_str())),
        ("auth", js(server.auth.as_str())),
        ("oauth_status", js(status)),
        ("oauth_client_configured", js(own_client)),
        ("tools", list(tools.iter().map(tool))),
    ]))
}

/// Where the skill stands in the account of each Claude Desktop that reported its own.
fn in_accounts(skill: &Skill, agents: &[(Agent, Machine)]) -> JsValue {
    let status = |(agent, machine): &(Agent, Machine)| {
        let report = agent.account_skills.as_ref()?;
        if agent.cli_kind != "claude_desktop" {
            return None;
        }
        let Some(JsValue::Array(skills)) = report.get("skills") else {
            return None;
        };
        let slug = js(skill.slug.as_str());
        let found = skills.iter().find(|item| item.get("slug") == Some(&slug));
        let found = found.and_then(|item| item.get("status").cloned());
        Some(object([
            ("agent_id", js(agent.id.as_str())),
            ("machine_hostname", js(machine.hostname.as_str())),
            (
                "checked_at",
                report.get("checked_at").cloned().unwrap_or(JsValue::Null),
            ),
            ("status", found.unwrap_or_else(|| js("missing"))),
        ]))
    };
    list(agents.iter().filter_map(status))
}

pub fn skill(skill: &Skill, agents: &[(Agent, Machine)]) -> JsValue {
    object([
        ("id", js(skill.id.as_str())),
        ("slug", js(skill.slug.as_str())),
        ("display_name", js(skill.display_name.as_str())),
        ("description", js(skill.description.as_str())),
        ("body", js(skill.body.as_str())),
        ("version", js(skill.version)),
        ("content_hash", js(skill.content_hash.as_str())),
        ("source", js(skill.source.as_str())),
        ("source_path", js(skill.source_path.as_str())),
        ("source_ref", js(skill.source_ref.as_str())),
        ("claude_ai", in_accounts(skill, agents)),
    ])
}

pub fn agent(agent: &Agent, machine: &Machine) -> Data {
    let reported = agent.account_skills.clone().unwrap_or(JsValue::Null);
    Data::new(Some(&object([
        ("id", js(agent.id.as_str())),
        ("machine_id", js(agent.machine_id.as_str())),
        ("machine_hostname", js(machine.hostname.as_str())),
        ("cli_kind", js(agent.cli_kind.as_str())),
        ("cli_version", js(agent.cli_version.as_str())),
        ("enabled", js(agent.enabled)),
        ("last_connected_at", js(agent.last_connected_at.clone())),
        ("drift_detected", js(agent.drift_detected)),
        ("drift_detail", js(agent.drift_detail.as_str())),
        ("hot_reload", js(hot_reload(&agent.cli_kind))),
        ("account_skills", reported),
    ])))
}

pub fn agents(sql: &Sql<'_>, machine: &Machine) -> Result<JsValue> {
    let agents = sql.agents_of_machine(&machine.id)?;
    let shown = agents.iter().map(|one| agent(one, machine).into_value());
    Ok(list(shown))
}

pub fn machine(sql: &Sql<'_>, machine: &Machine, owner: &User) -> Result<JsValue> {
    Ok(object([
        ("id", js(machine.id.as_str())),
        ("hostname", js(machine.hostname.as_str())),
        ("os", js(machine.os.as_str())),
        ("daemon_version", js(machine.daemon_version.as_str())),
        ("last_seen_at", js(machine.last_seen_at.clone())),
        ("last_snapshot_hash", js(machine.last_snapshot_hash.clone())),
        ("user_id", js(machine.user_id.as_str())),
        ("user_email", js(owner.email.as_str())),
        ("agents", agents(sql, machine)?),
    ]))
}

pub fn audit_event(event: &AuditEvent) -> JsValue {
    object([
        ("id", js(event.id.as_str())),
        ("created_at", js(event.created_at.as_str())),
        ("actor_label", js(event.actor_label.as_str())),
        ("action", js(event.action.as_str())),
        ("target_type", js(event.target_type.as_str())),
        ("target_id", js(event.target_id.as_str())),
        ("detail", event.detail.clone()),
    ])
}

pub fn tool_call(call: &ToolCall) -> JsValue {
    object([
        ("id", js(call.id.as_str())),
        ("created_at", js(call.created_at.as_str())),
        ("agent_instance_id", js(call.agent_instance_id.clone())),
        ("server_slug", js(call.server_slug.as_str())),
        ("tool_name", js(call.tool_name.as_str())),
        ("exposed_name", js(call.exposed_name.as_str())),
        ("decision", js(call.decision.as_str())),
        ("denial_reason", js(call.denial_reason.as_str())),
        ("duration_ms", js(call.duration_ms)),
        ("error", js(call.error.as_str())),
        ("principal", js(call.principal.clone())),
        ("run_id", js(call.run_id.clone())),
        ("intent_id", js(call.intent_id.clone())),
        ("call_id", js(call.call_id.clone())),
    ])
}
