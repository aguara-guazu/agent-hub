//! The accounts of the servers that ask for one. The browser authorizes, and only its return, that
//! has no session, brings the code: the `state` of the request proves whose it is.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hub_contracts::ContractError;
use hub_contracts::core::{ServerAuth, Transport};
use hub_contracts::memory::trimmed;
use hub_mcp::network;
use hub_mcp::oauth::{
    AUTHORIZATION_REQUIRED_MESSAGE, Callback, Outcome, Provider, ProviderOptions,
};
use hub_memory::data::{Data, js, object};
use hub_memory::error::Result;
use hub_memory::{Body, Request, Response};

use super::catalog::{find, forget_account, view};
use super::{Answer, Endpoint, as_user, id, ok, quick, slow};
use crate::catalog::retry;
use crate::events::Scope;
use crate::hub::Hub;
use crate::input::{body, invalid, only, optional, refuse, required};
use crate::session;
use crate::store::{Server, User};

pub(super) const CALLBACK: &str = "/api/oauth/callback";

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/api/oauth/settings", settings),
    slow("GET", CALLBACK, callback),
    slow("POST", "/api/catalog/servers/:id/oauth/start", start),
    slow("POST", "/api/catalog/servers/:id/oauth/client", client),
    slow("POST", "/api/catalog/servers/:id/oauth/logout", logout),
];

/// How long the person has to authorize in the browser.
const PATIENCE: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy)]
enum Language {
    Es,
    En,
}

/// What the page of the return says. `{name}`, `{count}` and `{error}` are filled in.
struct Texts {
    code: &'static str,
    close: &'static str,
    unknown: [&'static str; 2],
    gone: [&'static str; 2],
    stale: [&'static str; 2],
    denied: &'static str,
    codeless: [&'static str; 2],
    unfinished: &'static str,
    authorized: &'static str,
    one: &'static str,
    many: &'static str,
    unanswered: &'static str,
}

const ES: Texts = Texts {
    code: "es",
    close: "Podés cerrar esta pestaña y volver a Agent Hub.",
    unknown: [
        "Solicitud desconocida o vencida",
        "Volvé a Agent Hub y usá «Autorizar cuenta» otra vez.",
    ],
    gone: [
        "El servidor ya no existe",
        "Se eliminó del catálogo mientras autorizabas.",
    ],
    stale: [
        "El servidor cambió durante la autorización",
        "Ya no usa OAuth o cambió su URL. Volvé a Agent Hub y usá «Autorizar cuenta» otra vez.",
    ],
    denied: "La autorización no se completó",
    codeless: [
        "Falta el código de autorización",
        "El servidor volvió sin el parámetro code.",
    ],
    unfinished: "No se pudo completar la autorización",
    authorized: "Cuenta autorizada",
    one: "{name}: {count} herramienta disponible.",
    many: "{name}: {count} herramientas disponibles.",
    unanswered: "{name} quedó autorizado, pero la verificación falló: {error}",
};

const EN: Texts = Texts {
    code: "en",
    close: "You can close this tab and go back to Agent Hub.",
    unknown: [
        "Unknown or expired request",
        "Go back to Agent Hub and use “Authorize account” again.",
    ],
    gone: [
        "The server no longer exists",
        "It was removed from the catalog while you were authorizing.",
    ],
    stale: [
        "The server changed during authorization",
        "It no longer uses OAuth or its URL changed. Go back to Agent Hub and use “Authorize \
         account” again.",
    ],
    denied: "Authorization was not completed",
    codeless: [
        "Authorization code missing",
        "The server returned without the code parameter.",
    ],
    unfinished: "Could not complete the authorization",
    authorized: "Account authorized",
    one: "{name}: {count} tool available.",
    many: "{name}: {count} tools available.",
    unanswered: "{name} is authorized, but the check failed: {error}",
};

impl Language {
    /// The first one of an `Accept-Language` that the pages have.
    fn of(request: &Request) -> Option<Self> {
        let accepted = request.header("accept-language")?;
        accepted.split(',').find_map(|part| {
            let tag = trimmed(part).split([';', '-']).next()?;
            match tag.to_lowercase().as_str() {
                "es" => Some(Self::Es),
                "en" => Some(Self::En),
                _ => None,
            }
        })
    }

    fn texts(self) -> &'static Texts {
        match self {
            Self::Es => &ES,
            Self::En => &EN,
        }
    }
}

struct Waiting {
    server: String,
    url: String,
    until: Instant,
    /// The one of the app, that the browser may not share.
    language: Option<Language>,
}

/// The authorizations in course, by their `state`.
#[derive(Default)]
pub struct Pending(Mutex<HashMap<String, Waiting>>);

impl Pending {
    fn current(&self) -> MutexGuard<'_, HashMap<String, Waiting>> {
        let mut waiting = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.retain(|_, one| one.until > Instant::now());
        waiting
    }
}

fn provider(hub: &Hub, server: &Server) -> std::result::Result<Provider, String> {
    let client = network::remote_client().map_err(|error| error.to_string())?;
    let provider = Provider::new(ProviderOptions {
        store: hub.oauth.clone(),
        server_id: server.id.clone(),
        server_url: server.url.clone(),
        redirect_url: hub.config.oauth_redirect_url.clone(),
        interactive: true,
        client,
        headers: Vec::new(),
    });
    provider.map_err(|error| error.to_string())
}

fn start(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let (user, server) = hub.store.work(|sql| {
            let user = session::user(sql, &hub.signer, &request)?;
            let server = find(sql, &user, id(&request))?;
            Ok((user, server))
        })?;
        if server.transport != Transport::Http || server.auth != ServerAuth::Oauth {
            return invalid("este server no usa OAuth");
        }
        if trimmed(&server.url).is_empty() {
            return invalid("el server no tiene URL");
        }
        let failed = |error: String| {
            let message = format!("no se pudo iniciar la autorización: {error}");
            ContractError::new(502, message)
        };
        let provider = provider(&hub, &server).map_err(failed)?;
        let outcome = provider.authorize(None, None, None).await;
        match outcome.map_err(|error| failed(error.to_string()))? {
            Outcome::Authorized => {
                // The account was still good: there is nothing to do in the browser.
                let _ = retry::check(&hub, &server).await?;
                hub.store.work(|sql| {
                    let server = view(&hub, sql, &user, &server.id)?;
                    ok(object([("status", js("authorized")), ("server", server)]))
                })
            }
            Outcome::Redirect => {
                let state = provider.pending_state();
                let state = state.map_err(|error| hub.broken("oauth", &error))?;
                let (Some(url), Some(state)) = (provider.authorization_url(), state) else {
                    let message = "el servidor de autorización no devolvió una URL utilizable";
                    return refuse(502, message);
                };
                let waiting = Waiting {
                    server: server.id,
                    url: server.url,
                    until: Instant::now() + PATIENCE,
                    language: Language::of(&request),
                };
                hub.authorizing.current().insert(state, waiting);
                ok(object([
                    ("status", js("redirect")),
                    ("authorization_url", js(url)),
                ]))
            }
        }
    })
}

fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn page(status: u16, texts: &Texts, title: &str, detail: &str) -> Response {
    let (title, detail, close) = (escaped(title), escaped(detail), escaped(texts.close));
    let html = format!(
        r#"<!doctype html><html lang="{code}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{title} · Agent Hub</title>
<style>body{{font-family:-apple-system,system-ui,sans-serif;background:#0f1412;color:#e8ede9;display:grid;place-items:center;min-height:100vh;margin:0}}main{{max-width:32rem;padding:2rem}}h1{{font-size:1.4rem}}p{{color:#a7b0aa;line-height:1.5}}</style></head>
<body><main><h1>{title}</h1><p>{detail}</p><p>{close}</p></main></body></html>"#,
        code = texts.code,
    );
    let response = Response {
        status,
        headers: Vec::new(),
        body: Body::Bytes(html.into_bytes()),
    };
    response.header("content-type", "text/html; charset=utf-8")
}

/// The same address, but for how its end is written.
fn same_url(a: &str, b: &str) -> bool {
    let plain = |url| trimmed(url).trim_end_matches('/');
    plain(a) == plain(b)
}

/// Shown in the catalog until the next check.
fn unauthorized(hub: &Hub, server: &Server, error: String) -> Result<()> {
    hub.store.work(|sql| {
        sql.update_server(&server.id, vec![("last_probe_error", error.into())])?;
        sql.policy_changed(Scope::User, &server.user_id)
    })
}

async fn exchange(
    hub: &Hub,
    server: &Server,
    callback: Callback<'_>,
) -> std::result::Result<(), String> {
    let provider = provider(hub, server)?;
    match provider.authorize(Some(callback), None, None).await {
        Ok(Outcome::Authorized) => Ok(()),
        Ok(Outcome::Redirect) => Err("el servidor no entregó tokens".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

fn callback(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let query = Data::new(Some(&request.query));
        let given = |key: &str| query.string(key).filter(|value| !value.is_empty());
        let state = given("state").unwrap_or_default();
        let waiting = hub.authorizing.current().remove(&state);
        let own = waiting.as_ref().and_then(|waiting| waiting.language);
        let language = own.or_else(|| Language::of(&request));
        let texts = language.unwrap_or(Language::Es).texts();
        let say = |status, [title, detail]: [&str; 2]| Ok(page(status, texts, title, detail));
        let Some(waiting) = waiting else {
            return say(400, texts.unknown);
        };
        let Some(server) = hub.store.work(|sql| sql.server(&waiting.server))? else {
            return say(404, texts.gone);
        };
        let stale =
            |now: &Server| now.auth != ServerAuth::Oauth || !same_url(&now.url, &waiting.url);
        if stale(&server) {
            return say(409, texts.stale);
        }
        if let Some(error) = given("error") {
            let detail = given("error_description").unwrap_or(error);
            let error = format!("autorización rechazada: {detail}");
            unauthorized(&hub, &server, error)?;
            return say(400, [texts.denied, &detail]);
        }
        let Some(code) = given("code") else {
            return say(400, texts.codeless);
        };
        let brought = Callback {
            code: &code,
            state: &state,
        };
        if let Err(detail) = exchange(&hub, &server, brought).await {
            let error = format!("no se pudo canjear la autorización: {detail}");
            unauthorized(&hub, &server, error)?;
            return say(502, [texts.unfinished, &detail]);
        }
        let checked = retry::check(&hub, &server).await?;
        // Who closes the account or changes the server waits for the exchange, and then undoes it.
        let Some(now) = hub.store.work(|sql| sql.server(&server.id))? else {
            return say(404, texts.gone);
        };
        if stale(&now) || !hub.oauth.has_tokens(&server.id).unwrap_or(false) {
            return say(409, texts.stale);
        }
        let (template, value) = match checked {
            Ok(1) => (texts.one, "1".to_owned()),
            Ok(tools) => (texts.many, tools.to_string()),
            Err(error) => (texts.unanswered, error),
        };
        // The name goes last: what it says is not a template.
        let (before, after) = template.split_once("{name}").unwrap_or((template, ""));
        let after = after.replace("{count}", &value).replace("{error}", &value);
        let detail = format!("{before}{}{after}", server.display_name);
        say(200, [texts.authorized, &detail])
    })
}

/// What has to be registered at the provider when the client is created by hand.
fn settings(hub: &Hub, request: &Request) -> Result<Response> {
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

fn client(hub: Arc<Hub>, request: Request) -> Answer {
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

fn logout(hub: Arc<Hub>, request: Request) -> Answer {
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
