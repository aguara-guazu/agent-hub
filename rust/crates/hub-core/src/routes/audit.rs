//! What was done and which tools were called.

use hub_memory::data::{js, object};
use hub_memory::error::Result;
use hub_memory::{Request, Response};

use super::{Endpoint, as_admin, as_user, ok, owned_agent, quick};
use crate::hub::Hub;
use crate::input::{limit, query};
use crate::{ledger, views};

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/api/audit/events", events),
    quick("GET", "/api/audit/tool-calls", tool_calls),
    quick("GET", "/api/audit/verify", verify),
];

fn events(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let action = query(request, "action");
        let organization = &user.organization_id;
        let events = sql.audit_events(organization, action.as_deref(), limit(request))?;
        ok(views::list(events.iter().map(views::audit_event)))
    })
}

fn tool_calls(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let agent = match query(request, "agent_id") {
            Some(id) => Some(owned_agent(sql, &user, &id)?.0.id),
            None => None,
        };
        let of = (!user.is_admin()).then_some(user.id.as_str());
        let organization = &user.organization_id;
        let calls = sql.tool_calls(organization, of, agent.as_deref(), limit(request))?;
        ok(views::list(calls.iter().map(views::tool_call)))
    })
}

fn verify(hub: &Hub, request: &Request) -> Result<Response> {
    as_admin(hub, request, |sql, admin| {
        let broken = ledger::broken_at(sql, &admin.organization_id)?;
        ok(object([
            ("ok", js(broken.is_none())),
            ("broken_at", js(broken)),
        ]))
    })
}
