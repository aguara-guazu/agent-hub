//! The MCP servers of the catalog.

use std::sync::Arc;

use hub_contracts::core::{ServerAuth, Transport};
use hub_contracts::memory::trimmed;
use hub_js::JsValue;
use hub_mcp::oauth::AUTHORIZATION_REQUIRED_MESSAGE;
use hub_memory::data::{Data, js, object};
use hub_memory::error::Result;
use hub_memory::{Request, Response};

use super::{Answer, Endpoint, as_user, done, id, ok, quick, slow};
use crate::catalog::reconcile::TOOL_MISSING;
use crate::events::Scope;
use crate::hub::Hub;
use crate::input::{
    body, catalog_slug, flag, invalid, only, optional, refuse, required, restorable, secret_refs,
};
use crate::store::{Fields, NewServer, Server, Sql, User, column};
use crate::{session, views};

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/api/catalog/servers", servers),
    quick("POST", "/api/catalog/servers", add),
    slow("PATCH", "/api/catalog/servers/:id", change),
    quick("DELETE", "/api/catalog/servers/:id", remove),
    quick("POST", "/api/catalog/servers/:id/restore", restore),
    quick("POST", "/api/catalog/servers/:id/approve", approve),
    quick("GET", "/api/oauth/settings", oauth_settings),
    slow(
        "POST",
        "/api/catalog/servers/:id/oauth/client",
        oauth_client,
    ),
    slow(
        "POST",
        "/api/catalog/servers/:id/oauth/logout",
        oauth_logout,
    ),
];

const FIELDS: [&str; 18] = [
    "display_name",
    "description",
    "transport",
    "command",
    "args",
    "env",
    "cwd",
    "url",
    "headers",
    "secret_refs",
    "requires_host_access",
    "container_image",
    "allow_hosts",
    "allow_ports",
    "read_mounts",
    "write_mounts",
    "auth",
    "slug",
];

fn servers(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let servers = sql.servers_of_user(&user.id)?;
        let shown = servers
            .iter()
            .map(|server| views::server(sql, &hub.oauth, server));
        ok(JsValue::Array(shown.collect::<Result<_>>()?))
    })
}

pub(super) fn find(sql: &Sql<'_>, user: &User, id: &str) -> Result<Server> {
    match sql.server(id)?.filter(|server| server.user_id == user.id) {
        Some(server) => Ok(server),
        None => refuse(404, "el MCP server no existe"),
    }
}

fn view(hub: &Hub, sql: &Sql<'_>, user: &User, id: &str) -> Result<JsValue> {
    views::server(sql, &hub.oauth, &find(sql, user, id)?)
}

struct Payload {
    transport: Option<Transport>,
    auth: Option<ServerAuth>,
    columns: Fields,
}

/// The columns that were given.
fn payload(data: &Data) -> Result<Payload> {
    let given = |name: &str| data.get(name).is_some();
    let mut columns = Fields::new();
    if given("display_name") {
        match required(data, "display_name") {
            Ok(name) => columns.push(("display_name", name.into())),
            Err(_) => return invalid("display_name no puede ser vacio"),
        }
    }
    let transport = match data.get("transport") {
        None => None,
        Some(_) => match data
            .string("transport")
            .as_deref()
            .and_then(Transport::parse)
        {
            None => return invalid("transport invalido"),
            found => found,
        },
    };
    let auth = match data.get("auth") {
        None => None,
        Some(_) => match data.string("auth").as_deref().and_then(ServerAuth::parse) {
            None => return invalid("auth invalido: none u oauth"),
            found => found,
        },
    };
    columns.extend(transport.map(|one| ("transport", one.as_str().to_owned().into())));
    columns.extend(auth.map(|one| ("auth", one.as_str().to_owned().into())));
    for name in ["description", "command", "cwd", "url", "container_image"] {
        if given(name) {
            columns.push((name, optional(data, name)?.into()));
        }
    }
    let lists = [
        "args",
        "allow_hosts",
        "read_mounts",
        "write_mounts",
        "allow_ports",
    ];
    for name in lists {
        match data.get(name) {
            None => {}
            Some(value @ JsValue::Array(_)) => columns.push(column(name, value)),
            Some(_) => return invalid(format!("el campo {name} debe ser una lista")),
        }
    }
    for name in ["env", "headers"] {
        match data.get(name) {
            None => {}
            Some(value @ JsValue::Object(_)) => columns.push(column(name, value)),
            Some(_) => return invalid(format!("el campo {name} debe ser un objeto")),
        }
    }
    if let Some(refs) = data.get("secret_refs") {
        columns.push(column("secret_refs", &secret_refs(refs)?));
    }
    if given("requires_host_access") {
        match flag(data, "requires_host_access") {
            Some(access) => columns.push(("requires_host_access", access.into())),
            None => return invalid("requires_host_access debe ser booleano"),
        }
    }
    Ok(Payload {
        transport,
        auth,
        columns,
    })
}

fn add(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let data = body(request)?;
        only(&data, &FIELDS)?;
        let slug = required(&data, "slug")?;
        catalog_slug(&slug)?;
        required(&data, "display_name")?;
        let transport = Transport::parse(&required(&data, "transport")?);
        let payload = payload(&data)?;
        let blank =
            |name: &str| -> Result<bool> { Ok(trimmed(&optional(&data, name)?).is_empty()) };
        if transport == Some(Transport::Stdio) && blank("command")? {
            return invalid("un server stdio necesita un comando");
        }
        if transport == Some(Transport::Http) && blank("url")? {
            return invalid("un server http necesita una URL");
        }
        if payload.auth == Some(ServerAuth::Oauth) && transport != Some(Transport::Http) {
            return invalid("OAuth solo aplica a servers http");
        }
        if sql.server_by_slug(&user.id, &slug)?.is_some() {
            return refuse(409, format!("ya tenes un MCP server con el slug {slug}"));
        }
        let id = sql.insert_server(NewServer {
            user_id: &user.id,
            slug: &slug,
            fields: payload.columns,
        })?;
        sql.policy_changed(Scope::User, &user.id)?;
        Ok(Response::json(201, view(hub, sql, &user, &id)?))
    })
}

/// The same server for an account: spaces and a last `/` do not count.
pub(super) fn same_url(a: &str, b: &str) -> bool {
    let plain = |url: &str| trimmed(url).trim_end_matches('/').to_owned();
    plain(a) == plain(b)
}

/// The account goes with its server: without OAuth, or at another address, it has no use.
fn change(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let read = |sql: &Sql<'_>| {
            let user = session::user(sql, &hub.signer, &request)?;
            let server = find(sql, &user, id(&request))?;
            let data = body(&request)?;
            only(&data, &FIELDS[..FIELDS.len() - 1])?;
            let payload = payload(&data)?;
            let auth = payload.auth.unwrap_or(server.auth);
            let transport = payload.transport.unwrap_or(server.transport);
            if auth == ServerAuth::Oauth && transport != Transport::Http {
                return invalid("OAuth solo aplica a servers http");
            }
            let moved = data
                .string("url")
                .is_some_and(|url| !same_url(&url, &server.url));
            let leaves = server.auth == ServerAuth::Oauth && (auth != ServerAuth::Oauth || moved);
            Ok((user, server, payload.columns, leaves))
        };
        let (user, server, columns, leaves) = hub.store.work(read)?;
        if leaves {
            forget_account(&hub, &server.id).await?;
        }
        hub.store.work(|sql| {
            sql.update_server(&server.id, columns)?;
            sql.policy_changed(Scope::User, &user.id)?;
            ok(view(&hub, sql, &user, &server.id)?)
        })
    })
}

async fn forget_account(hub: &Hub, server: &str) -> Result<()> {
    match hub.oauth.delete(server).await {
        Ok(()) => Ok(()),
        Err(error) => Err(hub.broken("oauth", &error)),
    }
}

/// Out of the catalog at once. It can be brought back for a while.
fn remove(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let server = find(sql, &user, id(request))?;
        sql.delete_server(&server.id)?;
        sql.policy_changed(Scope::User, &user.id)?;
        done()
    })
}

fn restore(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let id = id(request);
        let deleted = sql.deleted_server(id)?.filter(|server| {
            let at = server.deleted_at.as_deref();
            server.user_id == user.id && at.is_some_and(restorable)
        });
        let Some(deleted) = deleted else {
            if sql
                .server(id)?
                .is_some_and(|server| server.user_id == user.id)
            {
                return refuse(409, "el MCP server no está eliminado");
            }
            let message = "el MCP server no existe o ya venció el plazo para restaurarlo";
            return refuse(404, message);
        };
        let slug = &deleted.slug;
        if sql.server_by_slug(&user.id, slug)?.is_some() {
            return refuse(409, format!("ya tenes otro MCP server con el slug {slug}"));
        }
        sql.restore_server(id)?;
        sql.policy_changed(Scope::User, &user.id)?;
        ok(view(hub, sql, &user, id)?)
    })
}

/// The person accepts the definitions that changed. What the server no longer has stays out.
fn approve(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let server = find(sql, &user, id(request))?;
        for tool in sql.tools_of_server(&server.id)? {
            if tool.quarantine_reason != TOOL_MISSING {
                let fields = vec![
                    ("quarantined", false.into()),
                    ("quarantine_reason", String::new().into()),
                ];
                sql.update_tool(&tool.id, fields)?;
            }
        }
        sql.policy_changed(Scope::User, &user.id)?;
        ok(view(hub, sql, &user, &server.id)?)
    })
}

/// What has to be registered at the provider when the client is created by hand.
fn oauth_settings(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |_, _| {
        let url = hub.config.oauth_redirect_url.as_str();
        ok(object([("redirect_url", js(url))]))
    })
}

fn needs_authorization(hub: &Hub, user: &User, server: &Server) -> Result<Response> {
    hub.store.work(|sql| {
        if server.auth == ServerAuth::Oauth {
            let error = AUTHORIZATION_REQUIRED_MESSAGE.to_owned();
            sql.update_server(&server.id, vec![("last_probe_error", error.into())])?;
        }
        sql.policy_changed(Scope::User, &user.id)?;
        ok(view(hub, sql, user, &server.id)?)
    })
}

fn oauth_client(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let (user, server, client, secret) = hub.store.work(|sql| {
            let user = session::user(sql, &hub.signer, &request)?;
            let server = find(sql, &user, id(&request))?;
            if server.auth != ServerAuth::Oauth {
                return invalid("este server no usa OAuth");
            }
            let data = body(&request)?;
            only(&data, &["client_id", "client_secret"])?;
            let client = trimmed(&required(&data, "client_id")?).to_owned();
            if client.is_empty() {
                return invalid("client_id no puede ser vacio");
            }
            let secret = trimmed(&optional(&data, "client_secret")?).to_owned();
            Ok((user, server, client, secret))
        })?;
        // To the file of the server, that only its person reads. Never to the database.
        let secret = Some(secret.as_str()).filter(|secret| !secret.is_empty());
        hub.oauth
            .save_client_credentials(&server.id, &server.url, &client, secret)
            .await
            .map_err(|error| hub.broken("oauth", &error))?;
        needs_authorization(&hub, &user, &server)
    })
}

fn oauth_logout(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let (user, server) = hub.store.work(|sql| {
            let user = session::user(sql, &hub.signer, &request)?;
            let server = find(sql, &user, id(&request))?;
            Ok((user, server))
        })?;
        forget_account(&hub, &server.id).await?;
        needs_authorization(&hub, &user, &server)
    })
}
