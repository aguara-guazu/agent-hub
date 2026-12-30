//! Computers of the person and the clients found in each.

use hub_contracts::core::{CliKind, now_iso};
use hub_js::JsValue;
use hub_memory::data::{Data, js, object, to_text};
use hub_memory::error::Result;
use hub_memory::{Request, Response};

use super::{Endpoint, as_user, done, id, ok, owned_agent, quick};
use crate::events::Scope;
use crate::hub::Hub;
use crate::input::{body, flag, invalid, optional, refuse, required};
use crate::ledger::{self, Actor, Entry};
use crate::store::{Agent, Machine, NewAgent, Sql, User};
use crate::{session, views};

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/api/machines", machines),
    quick("POST", "/api/machines/enroll", enroll),
    quick("DELETE", "/api/machines/:id", remove),
    quick("POST", "/api/machines/:id/agents", detected),
    quick("PATCH", "/api/machines/agents/:id", change_agent),
];

fn machines(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let machines = if user.is_admin() {
            sql.machines_of_org(&user.organization_id)?
        } else {
            let own = sql.machines_of_user(&user.id)?.into_iter();
            own.map(|machine| (machine, user.clone())).collect()
        };
        let shown = machines
            .iter()
            .map(|(machine, owner)| views::machine(sql, machine, owner));
        ok(JsValue::Array(shown.collect::<Result<_>>()?))
    })
}

/// Gives a computer a new credential; the ones it had stop working.
fn enroll(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let body = body(request)?;
        let hostname = required(&body, "hostname")?;
        let os = optional(&body, "os")?;
        let version = optional(&body, "daemon_version")?;
        let mut revoked = 0;
        let id = match sql.machine_by_hostname(&user.id, &hostname)? {
            None => sql.insert_machine(&user.id, &hostname, &os, &version)?,
            Some(machine) => {
                let known = [("os", os), ("daemon_version", version)];
                let known = known.into_iter().filter(|(_, value)| !value.is_empty());
                let fields = known.map(|(name, value)| (name, value.into())).collect();
                sql.update_machine(&machine.id, fields)?;
                revoked = sql.revoke_tokens_of_machine(&machine.id, &now_iso())?;
                machine.id
            }
        };
        let Some(machine) = sql.machine(&id)? else {
            return refuse(404, "maquina inexistente");
        };
        let (token, hash) = session::new_daemon_token()?;
        sql.insert_token(&machine, &format!("daemon@{hostname}"), &hash)?;
        let detail = object([
            ("hostname", js(machine.hostname.as_str())),
            ("os", js(machine.os.as_str())),
            ("revoked_tokens", js(revoked)),
        ]);
        note(
            sql,
            &user,
            "machine.enroll",
            ("machine", &machine.id),
            detail,
        )?;
        ok(object([
            ("machine", views::machine(sql, &machine, &user)?),
            ("token", js(token)),
        ]))
    })
}

fn note(
    sql: &Sql<'_>,
    user: &User,
    action: &str,
    target: (&str, &str),
    detail: JsValue,
) -> Result<()> {
    let entry = Entry {
        organization_id: &user.organization_id,
        actor: Actor::User(user),
        action,
        target,
        detail,
    };
    ledger::record(sql, entry)
}

fn remove(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let machine = sql.machine(id(request))?;
        let owner = match &machine {
            Some(machine) => sql.user(&machine.user_id)?,
            None => None,
        };
        let allowed = owner.is_some_and(|owner| {
            owner.id == user.id
                || (user.is_admin() && owner.organization_id == user.organization_id)
        });
        let Some(machine) = machine.filter(|_| allowed) else {
            return refuse(404, "maquina inexistente");
        };
        sql.revoke_tokens_of_machine(&machine.id, &now_iso())?;
        let detail = object([("hostname", js(machine.hostname))]);
        note(
            sql,
            &user,
            "machine.delete",
            ("machine", &machine.id),
            detail,
        )?;
        sql.delete_machine(&machine.id)?;
        done()
    })
}

/// What the daemon found installed in its computer.
fn detected(hub: &Hub, request: &Request) -> Result<Response> {
    hub.store.work(|sql| {
        let daemon = session::daemon(sql, request)?;
        if id(request) != daemon.machine.id {
            return refuse(403, "el token no corresponde a esa maquina");
        }
        let body = body(request)?;
        let found = match body.get("agents") {
            Some(JsValue::Array(found)) => found.as_slice(),
            _ => &[],
        };
        let mut known = sql.agents_of_machine(&daemon.machine.id)?;
        for item in found
            .iter()
            .filter(|item| matches!(item, JsValue::Object(_)))
        {
            let item = Data::new(Some(item));
            let kind = item.some("cli_kind").map(to_text).unwrap_or_default();
            if CliKind::parse(&kind).is_none() {
                return invalid(format!("cli_kind invalido: {kind}"));
            }
            let version = item.string("cli_version").unwrap_or_default();
            let path = item.string("config_path").unwrap_or_default();
            match known.iter().find(|agent| agent.cli_kind == kind) {
                Some(agent) => update_agent(sql, agent, version, path)?,
                None => {
                    let id = sql.insert_agent(NewAgent {
                        machine_id: &daemon.machine.id,
                        cli_kind: &kind,
                        cli_version: &version,
                        config_path: &path,
                    })?;
                    let detail = object([("cli_kind", js(kind)), ("cli_version", js(version))]);
                    let entry = Entry {
                        organization_id: &daemon.user.organization_id,
                        actor: Actor::Named(&format!("daemon@{}", daemon.machine.hostname)),
                        action: "agent.detected",
                        target: ("agent_instance", &id),
                        detail,
                    };
                    ledger::record(sql, entry)?;
                    known.extend(sql.agent(&id)?);
                }
            }
        }
        ok(views::agents(sql, &daemon.machine)?)
    })
}

fn update_agent(sql: &Sql<'_>, agent: &Agent, version: String, path: String) -> Result<()> {
    let known = [("cli_version", version), ("config_path", path)];
    let known = known.into_iter().filter(|(_, value)| !value.is_empty());
    let fields = known.map(|(name, value)| (name, value.into())).collect();
    sql.update_agent(&agent.id, fields)
}

fn change_agent(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let (agent, machine) = owned_agent(sql, &user, id(request))?;
        let enabled = flag(&body(request)?, "enabled");
        if let Some(enabled) = enabled.filter(|enabled| *enabled != agent.enabled) {
            switch(sql, &user, (&agent, &machine), enabled)?;
        }
        let agent = sql.agent(&agent.id)?.unwrap_or(agent);
        ok(views::agent(&agent, &machine).into_value())
    })
}

fn switch(
    sql: &Sql<'_>,
    user: &User,
    (agent, machine): (&Agent, &Machine),
    enabled: bool,
) -> Result<()> {
    sql.update_agent(&agent.id, vec![("enabled", enabled.into())])?;
    let action = if enabled {
        "agent.enabled"
    } else {
        "agent.disabled"
    };
    let detail = object([
        ("cli_kind", js(agent.cli_kind.as_str())),
        ("hostname", js(machine.hostname.as_str())),
    ]);
    note(sql, user, action, ("agent_instance", &agent.id), detail)?;
    sql.policy_changed(Scope::Agent, &agent.id)
}
