//! `interhub/routes.ts`, what the console reads of the channels between hubs. Nothing here logs a
//! body, and no answer is cached.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::parse;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, coerced_number, object};
use hub_js::JsValue;
use serde_json::{Value, json};

use super::transport::Interhub;
use crate::data::{js, object as value};
use crate::error::Result;
use crate::module::{Access, Request, Response, Route};

const ORPHANS: &str = "/api/memory/interhub/orphans";
const ROSTER: &str = "/api/memory/interhub/channels/:id/roster";
const NO_CHANNEL: &str = "Canal entre hubs inexistente";

pub(super) static ROUTES: &[Route] = &[
    Route::new("GET", ORPHANS, Access::Session),
    Route::new("GET", ROSTER, Access::Session),
];

static PAGE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("limit", coerced_number().int().min(1).max(100).default(100)),
        ("offset", coerced_number().int().min(0).default(0)),
    ])
    .strict()
});
static PARAMS: LazyLock<Schema> = LazyLock::new(|| object(vec![("id", id())]).strict());
static SCOPE: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("project_id", id().optional())]).strict());

pub(super) async fn handle(
    hub: &Interhub,
    route: &'static Route,
    request: Request,
) -> Result<Response> {
    if !hub.replica.store.context.switches.collaboration() {
        let message = "La colaboración está desactivada en Ajustes";
        return Err(ContractError::new(403, message).into());
    }
    let answer = match route.path {
        ORPHANS => orphans(hub, &request).await?,
        _ => roster(hub, &request).await?,
    };
    Ok(Response::json(200, answer).header("Cache-Control", "no-store"))
}

async fn orphans(hub: &Interhub, request: &Request) -> Result<JsValue> {
    let page: Value = parse(&PAGE, Some(&request.query.to_serde()))?;
    let of = |name: &str| page[name].as_f64().unwrap_or_default() as usize;
    let (limit, offset) = (of("limit"), of("offset"));
    let channels = hub.list_orphans().await?;
    let shown = ["channel_id", "name", "hubs", "project_unlink_reason"];
    let items = channels.iter().skip(offset).take(limit).map(|channel| {
        let field = |name: &'static str| {
            let found = channel.get(name).cloned().unwrap_or(JsValue::Null);
            (name, found)
        };
        value(shown.map(field))
    });
    Ok(value([
        ("items", JsValue::Array(items.collect())),
        ("total", js(channels.len() as f64)),
        ("limit", js(limit as f64)),
        ("offset", js(offset as f64)),
    ]))
}

async fn roster(hub: &Interhub, request: &Request) -> Result<JsValue> {
    let params = json!({ "id": request.param("id") });
    let params: Value = parse(&PARAMS, Some(&params))?;
    let scope: Value = parse(&SCOPE, Some(&request.query.to_serde()))?;
    let missing = || ContractError::new(404, NO_CHANNEL);
    let project = scope["project_id"].as_str().ok_or_else(missing)?;
    let channel = params["id"].as_str().unwrap_or_default();
    let roster = hub.roster(channel, Some(Some(project.to_owned()))).await?;
    Ok(roster.ok_or_else(missing)?)
}
