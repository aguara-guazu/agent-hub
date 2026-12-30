//! `sharing/routes.ts`, the console of the shared projects, and the routes of the update hints.
//!
//! Plaintext recovery secrets leave only through the console: never through the tools, the prompts
//! or the peers.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::memory::id;
use hub_contracts::schema::{
    Schema, any, boolean, coerced_number, object, one_of, string, variants,
};
use hub_js::JsValue;
use hub_net::{encode_invitation, public_identity_schema};
use serde_json::{Value, json};

use crate::data::{js, object as value, string as string_of};
use crate::error::Result;
use crate::module::{Access, Request, Response, Route};
use crate::projects::entities::FOLDER;
use crate::sharing::network::SETTINGS;
use crate::sharing::operations::accept;
use crate::sharing::policy::{identity_of, identity_value, text_of};
use crate::sharing::publications::in_transaction;
use crate::sharing::services::Services;
use crate::sharing::update_hint::{MAX_WAIT_MS, version};
use crate::sharing::{archive, projects};
use crate::sql::json as row_json;
use crate::store::Store;

const CALL: &str = "/api/memory/sharing/call";
const HINT: &str = "/api/internal/update-hint";
const ANNOUNCE: &str = "/api/internal/update-hint/announce";

pub(crate) static ROUTES: &[Route] = &[
    Route::new("POST", CALL, Access::Session).body_limit(180_000_000),
    Route::new("GET", HINT, Access::Update),
    Route::new("POST", ANNOUNCE, Access::Update).body_limit(1024),
];

fn operation(name: &'static [&'static str], mut fields: Vec<(&'static str, Schema)>) -> Schema {
    fields.insert(0, ("operation", one_of(name)));
    object(fields).strict()
}

fn phrase() -> Schema {
    string().max(500)
}

static ADMIN: LazyLock<Schema> = LazyLock::new(|| {
    variants(
        "operation",
        vec![
            operation(&["status"], vec![]),
            operation(&["rename"], vec![("name", string().trim().min(1).max(120))]),
            operation(&["network"], vec![("settings", SETTINGS.clone())]),
            operation(&["create"], vec![("project_id", id())]),
            operation(
                &["join"],
                vec![
                    ("invitation", any().optional()),
                    ("folder", FOLDER.clone().optional()),
                    ("phrase", phrase().optional()),
                ],
            ),
            operation(
                &["member"],
                vec![
                    ("project_id", id()),
                    ("identity", public_identity_schema()),
                    ("role", one_of(&["owner", "maintainer", "reader"])),
                    ("invite", boolean()),
                    ("revoke", boolean().default(false)),
                ],
            ),
            operation(
                &["recover"],
                vec![("project_id", id()), ("phrase", phrase())],
            ),
            operation(&["recovery_phrase"], vec![("project_id", id())]),
            operation(&["export"], vec![("project_id", id())]),
            operation(
                &["restore"],
                vec![
                    ("archive", any().optional()),
                    ("folder", FOLDER.clone().optional()),
                    ("phrase", phrase().optional()),
                ],
            ),
            operation(
                &["pause"],
                vec![("project_id", id()), ("paused", boolean())],
            ),
            operation(&["resume_network"], vec![]),
        ],
    )
});

static PROJECT_OF: LazyLock<Schema> = LazyLock::new(|| object(vec![("project", id())]).loose());
static WAITED: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("after", coerced_number().int().min(0).default(0)),
        (
            "wait",
            coerced_number()
                .int()
                .min(0)
                .max(MAX_WAIT_MS as u32)
                .default(0),
        ),
    ])
});
static ANNOUNCED: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("version", version())]).strict());

fn checked(schema: &Schema, input: Option<&JsValue>) -> Result<Value> {
    let parsed = schema.parse(input.map(JsValue::to_serde).as_ref());
    Ok(parsed.map_err(ContractError::from)?)
}

fn text(input: &Value, name: &str) -> String {
    input[name].as_str().unwrap_or_default().to_owned()
}

fn optional(input: &Value, name: &str) -> Option<String> {
    input[name].as_str().map(str::to_owned)
}

#[allow(clippy::cast_precision_loss)]
fn number(value: i64) -> JsValue {
    JsValue::Number(value as f64)
}

pub(crate) async fn handle(
    store: &Store,
    services: &Services,
    route: &'static Route,
    request: Request,
) -> Result<Response> {
    match route.path {
        CALL => {
            let answer = call(store, services, request).await?;
            Ok(Response::json(200, answer).header("Cache-Control", "no-store"))
        }
        HINT => {
            let query = checked(&WAITED, Some(&request.query))?;
            let after = query["after"].as_f64().unwrap_or_default() as i64;
            let wait = query["wait"].as_f64().unwrap_or_default() as i64;
            let generation = services.hints.wait(after, wait, &request.cancel).await?;
            Ok(match generation {
                Some(generation) => {
                    Response::json(200, value([("generation", number(generation))]))
                }
                None => Response {
                    status: 204,
                    headers: Vec::new(),
                    body: crate::module::Body::Empty,
                },
            })
        }
        ANNOUNCE => {
            checked(&ANNOUNCED, request.body.as_ref())?;
            let body = request.body.as_ref().unwrap_or(&JsValue::Null);
            let version = string_of(body.get("version")).unwrap_or_default();
            let done = services.hints.announce(&version).await?;
            if done.announced > 0 {
                services.network.refresh().await;
            }
            #[allow(clippy::cast_precision_loss)]
            let count = |count: u64| JsValue::Number(count as f64);
            Ok(Response::json(
                200,
                value([
                    ("announced", count(done.announced)),
                    ("skipped", count(done.skipped)),
                ]),
            ))
        }
        _ => Err(ContractError::internal().into()),
    }
}

async fn status(store: &Store, services: &Services) -> Result<JsValue> {
    let identity =
        in_transaction(store, |book| Ok(identity_value(book.identity()?.public()))).await?;
    let network = services.network.status().await?;
    let pending = store.context.vault.read("p2p-reconcile-pending")?;
    let pending = pending.is_some_and(|pending| crate::data::truthy(Some(pending.expose())));
    let (projects, peers) = store
        .read(|sql| {
            let rows = |query: &str| -> Result<JsValue> {
                let rows = sql.query(query, &[])?;
                let rows = rows.iter().map(row_json).collect::<Result<Vec<_>>>()?;
                Ok(JsValue::Array(rows))
            };
            let projects = rows(
                "SELECT s.id,e.title,s.enabled,s.conflict,
          COALESCE(json_array_length(e.data,'$.folders'),0)=0 AS \"folderless:bool\"
          FROM shared_projects s JOIN entities e ON e.id=s.id WHERE s.id NOT IN (SELECT project_id FROM archived_projects)",
            )?;
            let peers = rows(
                "SELECT id,name,last_seen_at FROM shared_peers ORDER BY last_seen_at DESC LIMIT \
                 100",
            )?;
            Ok((projects, peers))
        })
        .await?;
    Ok(value([
        ("identity", identity),
        ("network", network),
        ("reconcile_pending", JsValue::Bool(pending)),
        ("projects", projects),
        ("peers", peers),
    ]))
}

async fn call(store: &Store, services: &Services, request: Request) -> Result<JsValue> {
    let input = checked(&ADMIN, request.body.as_ref())?;
    // Read from the request itself where the value is kept as received.
    let body = request.body.clone().unwrap_or(JsValue::Null);
    let raw = |name: &str| body.get(name).cloned().unwrap_or(JsValue::Null);
    let project = text(&input, "project_id");
    let network = &services.network;
    match text(&input, "operation").as_str() {
        "status" => status(store, services).await,
        "rename" => {
            let name = text(&input, "name");
            in_transaction(store, move |book| book.rename(&name)).await
        }
        "network" => network.configure(Some(&raw("settings"))).await,
        "create" => {
            let result = in_transaction(store, move |book| book.create(&project)).await?;
            network.memberships_changed().await;
            network.tick().await;
            Ok(result)
        }
        "join" => {
            let folder = optional(&input, "folder");
            let phrase = optional(&input, "phrase");
            let result = accept(store, raw("invitation"), folder, phrase, "user".into()).await?;
            network.memberships_changed().await;
            network.tick().await;
            Ok(result)
        }
        "member" => {
            let target: InterhubPeerIdentity = identity_of(&raw("identity"));
            let role = text(&input, "role");
            let invite = input["invite"] == json!(true);
            let revoke = input["revoke"] == json!(true);
            let invitation = in_transaction(store, move |book| {
                let packet = book.change_member(&project, &target, &role, invite, revoke)?;
                let code = encode_invitation(&packet).map_err(projects::net)?;
                Ok(value([("invitation", js(code.expose()))]))
            })
            .await?;
            network.memberships_changed().await;
            Ok(invitation)
        }
        "recover" => {
            let phrase = text(&input, "phrase");
            let recovered =
                in_transaction(store, move |book| book.recover(&project, &phrase)).await?;
            network.memberships_changed().await;
            Ok(recovered)
        }
        "recovery_phrase" => {
            in_transaction(store, move |book| book.recovery_phrase(&project)).await
        }
        "export" => in_transaction(store, move |book| archive::export(book, &project)).await,
        "restore" => {
            let file = raw("archive");
            checked(&PROJECT_OF, Some(&file))?;
            let target = text_of(&file, "project");
            let folder = optional(&input, "folder");
            let id = target.clone();
            let folder = in_transaction(store, move |book| {
                book.prepare_local_folder(&id, folder.as_deref())
            })
            .await?;
            let result = archive::restore(store, file, optional(&input, "phrase")).await?;
            if let Some(folder) = folder {
                let id = text_of(&result, "project_id");
                in_transaction(store, move |book| {
                    book.associate_local_folder(&id, &folder, "user")
                })
                .await?;
                store.changed();
            }
            network.memberships_changed().await;
            network.tick().await;
            Ok(result)
        }
        "pause" => {
            let paused = input["paused"] == json!(true);
            network.set_paused(&project, paused).await
        }
        "resume_network" => network.resume_network().await,
        _ => Err(ContractError::internal().into()),
    }
}
