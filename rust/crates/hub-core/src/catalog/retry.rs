//! Asks again the servers that did not answer: a computer that wakes up, a network that comes
//! back or a service that starts late fix themselves without the person.

use std::sync::Arc;
use std::time::Duration;

use hub_contracts::core::{ResourceType, RuleState, ServerAuth, Transport};
use hub_contracts::memory::trimmed;
use hub_contracts::modules::ModuleId;
use hub_memory::error::Result;
use tokio::task::JoinSet;

use super::reconcile;
use crate::events::Scope;
use crate::hub::Hub;
use crate::store::{Server, Sql};

/// Writes what `server` answered: how many tools, or why it did not.
fn settle(
    sql: &Sql<'_>,
    server: &Server,
    answer: &std::result::Result<Vec<reconcile::Discovered>, String>,
) -> Result<()> {
    match answer {
        Ok(tools) => reconcile::apply(sql, server, tools)?,
        Err(error) => reconcile::failed(sql, server, error)?,
    }
    sql.policy_changed(Scope::User, &server.user_id)
}

/// Asks `server` now. The person may have deleted it meanwhile.
pub async fn check(hub: &Hub, server: &Server) -> Result<std::result::Result<usize, String>> {
    let answer = hub.prober.ask(server).await;
    hub.store.work(|sql| match sql.server(&server.id)? {
        Some(server) => settle(sql, &server, &answer),
        None => Ok(()),
    })?;
    Ok(answer.map(|tools| tools.len()))
}

fn enabled(sql: &Sql<'_>, server: &Server) -> Result<bool> {
    let rule = sql.rule(&server.user_id, None, ResourceType::McpServer, &server.id)?;
    let off = rule.is_some_and(|rule| rule.state == RuleState::Off);
    Ok(sql.module(ModuleId::Mcp) && !off)
}

/// The ones that failed last time and that can answer: with somewhere to connect, with an account
/// when they ask for one, and that the person did not turn off.
fn failed(hub: &Hub) -> Result<Vec<Server>> {
    hub.store.work(|sql| {
        let mut servers = sql.all_servers()?;
        servers.retain(|server| {
            let target = match server.transport {
                Transport::Stdio => &server.command,
                Transport::Http => &server.url,
            };
            let account = server.auth != ServerAuth::Oauth
                || hub.oauth.has_tokens(&server.id).unwrap_or(false);
            !server.last_probe_error.is_empty() && !trimmed(target).is_empty() && account
        });
        let mut kept = Vec::new();
        for server in servers {
            if enabled(sql, &server)? {
                kept.push(server);
            }
        }
        Ok(kept)
    })
}

async fn again(hub: Arc<Hub>, server: Server) {
    let answer = hub.prober.ask(&server).await;
    let settled = hub.store.work(|sql| {
        let server = sql.server(&server.id)?;
        // Turned off or deleted while it was asked.
        let Some(server) = server else {
            return Ok(false);
        };
        let wanted = enabled(sql, &server)?;
        if wanted {
            settle(sql, &server, &answer)?;
        }
        Ok(wanted)
    });
    let said = match (settled, answer) {
        (Ok(false), _) => return,
        (Ok(true), Ok(tools)) => format!("conectó, {} herramientas", tools.len()),
        (Ok(true), Err(error)) => format!("sigue sin conectar ({error})"),
        (Err(error), _) => error.to_string(),
    };
    let line = format!("{}: {said}", server.slug);
    hub.config.log.write(&line, "[probe-retry] ");
}

/// One round, all at once.
pub async fn round(hub: &Arc<Hub>) -> Result<()> {
    let mut asking = JoinSet::new();
    for server in failed(hub)? {
        asking.spawn(again(hub.clone(), server));
    }
    asking.join_all().await;
    Ok(())
}

/// Until it is dropped.
pub async fn forever(hub: Arc<Hub>, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        if let Err(error) = round(&hub).await {
            let log = &hub.config.log;
            log.write(&error.to_string(), "[probe-retry] ");
        }
    }
}
