//! The effects connected over the catalog of the person behave as those the app of 1.0.3 wires:
//! which server of Jira each writing goes to and what turns the dispatch off. No server is reached:
//! the secret each one asks for is absent. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use hub_contracts::core::OrgRole;
use hub_contracts::modules::ModuleId;
use hub_core::effects::wiring::CoreEffects;
use hub_core::store::{NewServer, NewUser, Store as Hub};
use hub_core::upstream::Upstream;
use hub_gateway::secrets::SecretResolver;
use hub_js::JsValue;
use hub_mcp::oauth::OAuthStore;
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::{Web, WebAnswer, WebRequest};
use hub_memory::log::Log;
use hub_memory::schedules::contract::{DecisionRequest, Effects};
use hub_memory::schedules::store::Ledger;
use hub_memory::store::Store;
use hub_memory::{Context, Host, JobFailure, Reply, Signals, SystemClock, sql};
use hub_store::vault::Vault;
use hub_store::{Database, DatabaseOptions};
use serde_json::{Value, json};

const ABSENT: &str = r#"{"Authorization":"env://AGENTHUB_TEST_ABSENT_REFERENCE"}"#;

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

struct Offline;

impl Web for Offline {
    fn send(&self, _: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
}

fn catalog(case: &Value, folder: &Path) -> (Hub, String, String) {
    let hub = Hub::open(&folder.join("hub.db")).unwrap();
    let (organization, owner) = hub
        .work(|sql| {
            let organization = sql.insert_organization("o", "O")?;
            let owner = sql.insert_user(NewUser {
                organization_id: &organization,
                email: "a@localhost",
                full_name: "A",
                password_hash: "",
                org_role: OrgRole::Owner,
            })?;
            sql.insert_machine(&owner, "here", "os", "1")?;
            let mut chosen = None;
            for slug in case["servers"].as_array().unwrap() {
                let slug = slug.as_str().unwrap();
                let server = sql.insert_server(NewServer {
                    user_id: &owner,
                    slug,
                    fields: vec![
                        ("display_name", slug.to_owned().into()),
                        ("transport", "http".to_owned().into()),
                        ("url", "https://mcp.atlassian.com/v1/mcp".to_owned().into()),
                        // Nothing is connected: the reference is resolved first, and it is absent.
                        ("secret_refs", ABSENT.to_owned().into()),
                    ],
                })?;
                for tool in case["tools"].as_array().unwrap() {
                    let tool = tool.as_str().unwrap();
                    let exposed = format!("{slug}_{tool}").into();
                    sql.insert_tool(&server, tool, vec![("exposed_name", exposed)])?;
                }
                if case["chosen"] == slug {
                    chosen = Some(server);
                }
            }
            if let Some(asked) = case["chosen"].as_str() {
                sql.set_setting("jira.server_id", chosen.as_deref().unwrap_or(asked))?;
            }
            if case["memory_off"] == true {
                sql.set_setting(ModuleId::Memory.definition().setting, "0")?;
            }
            Ok::<_, hub_memory::Error>((organization, owner))
        })
        .unwrap();
    (hub, organization, owner)
}

fn automations(hub: &Hub, value: &str) {
    hub.work(|sql| sql.set_setting("automations_enabled", value))
        .unwrap();
}

async fn run(case: &Value, directory: PathBuf) -> Value {
    let (hub, organization, owner) = catalog(case, &directory);
    let vault = Arc::new(Vault::new(&directory));
    let store = Store::new(Context {
        db: Database::open(
            &directory.join("memory-v1.sqlite"),
            DatabaseOptions::default(),
        )
        .unwrap(),
        directory: directory.clone(),
        vault: vault.clone(),
        clock: Arc::new(SystemClock),
        signals: Arc::new(Quiet),
        switches: Arc::new(hub.clone()),
        host: Arc::new(Host {
            version: "1.0.3".to_owned(),
            system: "synthetic".to_owned(),
            home: "/synthetic/home".into(),
        }),
        log: Arc::new(Log::new(&directory.join("logs/hub.log"))),
    });
    let accounts = OAuthStore::new(directory.join("oauth"));
    let secrets = Arc::new(SecretResolver::default());
    let upstream = Arc::new(Upstream::new(&hub, &owner, &accounts, &secrets));
    let web = Arc::new(Offline);
    let google = Arc::new(GoogleAuth::new(
        vault,
        web.clone(),
        Arc::new(SystemClock),
        "http://127.0.0.1:4100/api/memory/google/callback".to_owned(),
    ));
    let effects = CoreEffects::connected(store.clone(), upstream, google, web);

    let request = effects
        .prepare_decision(DecisionRequest {
            run_id: "r".to_owned(),
            artifact_id: "a-r".to_owned(),
            owner_id: "runtime".to_owned(),
            project_ids: vec!["p".to_owned()],
            items: vec![JsValue::from(&case["item"])],
            expires_at: "2099-01-01T00:00:00.000Z".to_owned(),
        })
        .await
        .unwrap();
    sql::write(&store.context.db, move |sql| {
        Ledger::new(sql, 0).set_decision_ref("a-r", &request)
    })
    .await
    .unwrap();
    automations(&hub, "0");
    let review = effects.review().unwrap();
    let view = review.view("r").await.unwrap().unwrap().to_serde();
    let digest = view["digest"].as_str().unwrap().to_owned();
    review
        .decide("r", true, vec![1], Some(digest))
        .await
        .unwrap();
    if case["automations"] != "0" {
        automations(&hub, "1");
    }
    let actions = effects.action_tick().await.unwrap().unwrap().to_serde();
    let replies = effects.reply_tick().await.unwrap().unwrap().to_serde();
    let decisions = rusqlite::Connection::open(directory.join("decisions.sqlite")).unwrap();
    let mut statement = decisions
        .prepare("SELECT state, error_code FROM action_intents")
        .unwrap();
    let intents = statement.query_map([], |row| {
        let state: String = row.get(0)?;
        let code: Option<String> = row.get(1)?;
        Ok(json!({ "state": state, "error_code": code }))
    });
    let intents: Vec<_> = intents.unwrap().map(Result::unwrap).collect();
    let others = "SELECT count(*) FROM decision_requests WHERE owner_id <> ?";
    let others: i64 = decisions
        .query_row(others, [&owner], |row| row.get(0))
        .unwrap();
    let calls = hub
        .work(|sql| sql.tool_calls(&organization, Some(&owner), None, 50))
        .unwrap();
    let mut calls: Vec<_> = calls
        .iter()
        .map(|row| {
            json!([
                row.server_slug,
                row.tool_name,
                row.decision,
                row.denial_reason,
                row.principal
            ])
        })
        .collect();
    calls.sort_by_key(Value::to_string);
    json!([actions, replies, intents, calls, others == 0])
}

fn node(crate_: &Path, mode: &str, base: &Path, file: &Path) -> Vec<u8> {
    let ran = Command::new("node")
        .arg(crate_.join("tests/fixtures/connected-reference.mjs"))
        .arg(mode)
        .args([base, file])
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    ran.stdout
}

#[tokio::test(flavor = "multi_thread")]
async fn the_connected_effects_are_those_of_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-effects-connected-{}", std::process::id()));
    let crate_ = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = crate_.join("tests/fixtures/connected-cases.json");
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    node(crate_, "seed", &base, &file);
    let theirs = node(crate_, "run", &base, &file);
    let theirs: Vec<Value> = serde_json::from_slice(&theirs).unwrap();
    assert_eq!(theirs.len(), cases.len());

    let mut different = Vec::new();
    for (index, (case, there)) in cases.iter().zip(&theirs).enumerate() {
        let here = run(case, base.join("ours").join(index.to_string())).await;
        if &here != there {
            let name = &case["name"];
            different.push(format!("{name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    assert!(
        different.is_empty(),
        "{} differ\n{}",
        different.len(),
        different.join("\n")
    );
    // Windows keeps the files of a database that is still closing.
    let _ = std::fs::remove_dir_all(base);
}
