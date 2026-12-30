//! Jira settings, credentials of the sources and the browser authorization of Google.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::ID;
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, boolean, object, string};
use hub_js::JsValue;
use hub_store::Secret;
use serde_json::{Value, json};

use crate::connectors::google_auth::{GMAIL_SCOPE, GMAIL_SEND_SCOPE};
use crate::connectors::{Connections, google_setup, jira_settings};
use crate::data::{js, object as value, string as string_of, truthy};
use crate::error::Result;
use crate::module::{Access, Body, Request, Response, Route};
use crate::sql::{one, text, write};

pub(super) const ROUTES: &[Route] = &[
    Route::new("GET", "/api/memory/jira-settings", Access::Session),
    Route::new("PUT", "/api/memory/jira-settings", Access::Session),
    Route::new("PUT", "/api/memory/credentials/:key", Access::Session),
    Route::new(
        "POST",
        "/api/memory/connectors/:id/google/start",
        Access::Session,
    ),
    Route::new("GET", "/api/memory/google/callback", Access::Open),
];

static CLIENT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("client_id", string().min(1).max(1000)),
        ("client_secret", string().max(2000).optional()),
    ])
    .strict()
});
static TOKEN: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("token", string().min(1).max(4000)),
        ("email", string().email().optional()),
    ])
    .strict()
});
static START: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("gmail_send", boolean().optional())]).strict());

const CONNECTED: &str = "<!doctype html><meta charset=\"utf-8\"><title>Google conectado</title>\
    <h1>Google conectado a Agent Hub</h1><p>La fuente quedó activa y empezó a sincronizar. Esta \
    ventana ya se puede cerrar.</p>";
const SEND_GRANTED: &str = "<p>El envío por Gmail quedó autorizado.</p>";
const SEND_REFUSED: &str =
    "<p>Google no concedió el envío por Gmail: la fuente sigue solo con lectura.</p>";
const PENDING: &str = "<!doctype html><meta charset=\"utf-8\"><title>Conexión pendiente</title>\
    <h1>No se completó la conexión</h1><p>Vuelve al hub y revisa el cliente OAuth antes de \
    reintentar.</p>";

fn page(status: u16, html: String) -> Response {
    Response {
        status,
        headers: Vec::new(),
        body: Body::Bytes(html.into_bytes()),
    }
    .header("Content-Type", "text/html; charset=utf-8")
    .header("Cache-Control", "no-store")
}

fn body(request: &Request) -> Option<Value> {
    request.body.as_ref().map(JsValue::to_serde)
}

fn configured() -> (&'static str, JsValue) {
    ("configured", js(true))
}

impl Connections {
    /// The route is shared with other modules, so the switch is read here and not by the registry.
    async fn save_credential(&self, request: &Request) -> Result<JsValue> {
        let context = &self.store.context;
        if !context.switches.enabled(ModuleId::Connections) {
            let message = "Módulo desactivado en Ajustes";
            return Err(ContractError::coded(409, message, "module_disabled").into());
        }
        let key = request.param("key").unwrap_or_default().to_owned();
        if key == "google-client" {
            let client = CLIENT.parse(body(request).as_ref())?;
            context
                .vault
                .save(&key, &Secret::new(JsValue::from(&client)))?;
            let (connector, url) = self.first_source().await?;
            return Ok(value([
                configured(),
                ("connector_id", js(connector)),
                ("authorization_url", js(url)),
            ]));
        }
        ID.parse(Some(&json!(key)))?;
        let connector = key.clone();
        let query = "SELECT provider FROM connectors WHERE id=$1";
        let provider = self.store.read(move |sql| {
            Ok(one(sql, query, &[connector.into()])?.map(|row| text(&row, "provider")))
        });
        let provider = provider.await?;
        check(provider.is_some(), "Conector inexistente", 404)?;
        let oauth = provider.as_deref() == Some("google");
        check(!oauth, "Google se conecta con OAuth", 422)?;
        let token = TOKEN.parse(body(request).as_ref())?;
        context
            .vault
            .save(&key, &Secret::new(JsValue::from(&token)))?;
        Ok(value([configured()]))
    }

    async fn start_google(&self, request: &Request) -> Result<JsValue> {
        let connector = request.param("id").unwrap_or_default().to_owned();
        ID.parse(Some(&json!(connector)))?;
        let sent = body(request).filter(|body| !body.is_null());
        let config = self.google_source(&connector).await?;
        let input = START.parse(Some(&sent.unwrap_or_else(|| json!({}))))?;
        let send = input["gmail_send"] == json!(true);
        let url = self.authorization(&connector, config, send)?;
        Ok(value([
            ("authorization_url", js(url)),
            ("gmail_send", js(send)),
        ]))
    }

    /// The page after a completed authorization, or `None` when it did not complete.
    async fn authorized(&self, query: &JsValue) -> Result<Option<String>> {
        let given = |key: &str| query.get(key).filter(|value| truthy(Some(value)));
        let message = "No se completó la autorización";
        let complete = given("state").is_some() && given("code").is_some();
        check(complete && given("error").is_none(), message, 400)?;
        let state = string_of(given("state")).unwrap_or_default();
        let code = string_of(given("code")).unwrap_or_default();
        let done = self.google.complete(&state, &code).await?;
        let connector = done.connector;
        // The setting follows what Google granted.
        let send =
            done.gmail_send_requested && self.google.granted(&connector, GMAIL_SEND_SCOPE)?;
        if send {
            let id = connector.clone();
            write(&self.store.context.db, move |sql| {
                sql.query(
                    "UPDATE connectors SET config=json_set(config,'$.gmail_send_enabled',\
                     json('true')),updated_at=now() WHERE id=$1 AND provider='google'",
                    &[id.into()],
                )?;
                Ok(())
            })
            .await?;
        }
        // The account is connected even if its source cannot be turned on.
        let _ = self.activate(connector).await;
        let notice = match (done.gmail_send_requested, send) {
            (false, _) => "",
            (true, true) => SEND_GRANTED,
            (true, false) => SEND_REFUSED,
        };
        Ok(Some(format!("{CONNECTED}{notice}")))
    }

    async fn activate(&self, connector: String) -> Result<()> {
        let gmail = self.google.granted(&connector, GMAIL_SCOPE)?;
        let work = move |sql: &hub_store::Transaction<'_>| {
            google_setup::activate_source(sql, &connector, gmail)
        };
        if write(&self.store.context.db, work).await? {
            self.store.changed();
        }
        Ok(())
    }

    pub(super) async fn route(&self, route: &'static Route, request: Request) -> Result<Response> {
        let db = &self.store.context.db;
        Ok(match (route.method, route.path) {
            ("GET", "/api/memory/jira-settings") => {
                Response::json(200, self.store.read(jira_settings::settings).await?)
            }
            ("PUT", "/api/memory/jira-settings") => {
                let sent = request.body.clone();
                let work =
                    move |sql: &hub_store::Transaction<'_>| jira_settings::save(sql, sent.as_ref());
                Response::json(200, write(db, work).await?)
            }
            ("PUT", "/api/memory/credentials/:key") => {
                Response::json(200, self.save_credential(&request).await?)
            }
            ("POST", "/api/memory/connectors/:id/google/start") => {
                Response::json(200, self.start_google(&request).await?)
            }
            ("GET", "/api/memory/google/callback") => match self.authorized(&request.query).await {
                Ok(Some(html)) => page(200, html),
                _ => page(400, PENDING.to_owned()),
            },
            _ => return Err(ContractError::internal().into()),
        })
    }
}
