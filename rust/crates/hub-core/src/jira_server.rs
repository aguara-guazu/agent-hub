//! The server of the catalog through which the hub writes in Jira.

use hub_js::JsValue;
use hub_memory::data::{js, object};
use hub_memory::error::Result;

use crate::store::{Server, Sql};
use crate::views;

/// Id of the server the person chose.
const CHOSEN: &str = "jira.server_id";
/// The person chose to have none, which is not the same as not having chosen.
const NONE: &str = "none";
/// The one used until the person chooses.
const DEFAULT_SLUG: &str = "atlassian-rovo";
/// They tell whose account it is and whom a ticket is assigned to, before writing on it.
const REQUIRED_TOOLS: [&str; 2] = ["atlassianUserInfo", "getJiraIssue"];

fn usable(sql: &Sql<'_>, server: &Server) -> Result<bool> {
    let tools = sql.tools_of_server(&server.id)?;
    let has = |name: &str| {
        let mut allowed = tools.iter().filter(|tool| !tool.quarantined);
        allowed.any(|tool| hub_js::lower(&tool.name) == hub_js::lower(name))
    };
    Ok(REQUIRED_TOOLS.into_iter().all(has))
}

/// Id of the server, checked against the catalog each time: when the chosen one is gone there is
/// none, instead of another in its place.
pub fn current(sql: &Sql<'_>, owner: &str) -> Result<Option<String>> {
    let chosen = sql.setting(CHOSEN).unwrap_or_default();
    match hub_contracts::memory::trimmed(&chosen) {
        NONE => Ok(None),
        "" => {
            let server = sql.server_by_slug(owner, DEFAULT_SLUG)?;
            match server {
                Some(server) if usable(sql, &server)? => Ok(Some(server.id)),
                _ => Ok(None),
            }
        }
        id => {
            let server = sql.server(id)?;
            Ok(server
                .filter(|server| server.user_id == owner)
                .map(|server| server.id))
        }
    }
}

/// The servers of the person, and the one in use.
pub fn selection(sql: &Sql<'_>, owner: &str) -> Result<JsValue> {
    let servers = sql.servers_of_user(owner)?;
    let options: Result<Vec<JsValue>> = servers
        .iter()
        .map(|server| {
            Ok(object([
                ("id", js(server.id.as_str())),
                ("name", js(server.display_name.as_str())),
                ("usable", js(usable(sql, server)?)),
            ]))
        })
        .collect();
    Ok(object([
        ("selected", js(current(sql, owner)?)),
        ("servers", views::list(options?)),
    ]))
}

/// `None` leaves the hub without where to write. The error is why the server was not taken.
pub fn choose(
    sql: &Sql<'_>,
    owner: &str,
    id: Option<&str>,
) -> Result<std::result::Result<(), &'static str>> {
    let Some(id) = id else {
        sql.set_setting(CHOSEN, NONE)?;
        return Ok(Ok(()));
    };
    let server = sql.server(id)?.filter(|server| server.user_id == owner);
    let Some(server) = server else {
        return Ok(Err("El servidor no existe o no pertenece al dueño"));
    };
    if !usable(sql, &server)? {
        return Ok(Err(
            "El servidor no publica atlassianUserInfo y getJiraIssue",
        ));
    }
    sql.set_setting(CHOSEN, &server.id)?;
    Ok(Ok(()))
}
