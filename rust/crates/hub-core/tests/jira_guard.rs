//! The guard of Jira answers as that of 1.0.3 over the same tools. Needs `node` and the compiled
//! packages.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use hub_contracts::core::{OrgRole, ResourceType, RuleState};
use hub_contracts::modules::ModuleId;
use hub_contracts::run_profiles::RunProfileKind;
use hub_core::effects::jira_guard::Guard;
use hub_core::effects::tools::{EffectTools, ServerTools, ToolFailure};
use hub_core::store::{NewRule, NewServer, NewUser, Store};
use hub_core::upstream::Upstream;
use hub_gateway::runtime::{CallResult, CallTrace};
use hub_gateway::secrets::SecretResolver;
use hub_js::{JsValue, stringify};
use hub_mcp::oauth::OAuthStore;
use hub_memory::Reply;
use hub_memory::schedules::daily::JiraGuard;
use serde_json::{Value, json};

/// The tools of a case: they say what it tells and note what they are asked.
struct Said {
    tools: Value,
    calls: Mutex<Vec<Value>>,
}

impl EffectTools for Said {
    fn enabled(&self, name: &str) -> bool {
        self.tools[name] != "denied"
    }

    fn call<'a>(&'a self, name: &'a str, arguments: JsValue) -> Reply<'a, CallResult, ToolFailure> {
        let arguments: Value = serde_json::from_str(&stringify(&arguments)).unwrap();
        self.calls.lock().unwrap().push(json!([name, arguments]));
        let answer = &self.tools[name];
        let given = match answer.as_str() {
            Some("denied") => Err(ToolFailure::Denied),
            Some(_) => Err(ToolFailure::Failed),
            None => Ok(CallResult {
                content: answer["text"]
                    .as_str()
                    .map(|text| JsValue::from(&json!({ "type": "text", "text": text })))
                    .into_iter()
                    .collect(),
                is_error: answer["error"] == true,
                structured_content: answer.get("content").map(JsValue::from),
            }),
        };
        Box::pin(async { given })
    }
}

#[tokio::test]
async fn the_guard_answers_as_1_0_3() {
    let crate_ = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = crate_.join("tests/fixtures/jira-guard-cases.json");
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let ran = Command::new("node")
        .arg(crate_.join("tests/fixtures/jira-guard-reference.mjs"))
        .arg(&file)
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let expected: Vec<Value> = serde_json::from_slice(&ran.stdout).unwrap();
    assert_eq!(expected.len(), cases.len());

    let mut different = Vec::new();
    for (case, there) in cases.iter().zip(&expected) {
        let said = Arc::new(Said {
            tools: case["tools"].clone(),
            calls: Mutex::default(),
        });
        let given: Option<Arc<dyn EffectTools>> = match case["server"] == true {
            true => Some(said.clone()),
            false => None,
        };
        let guard = Guard::over(Box::new(move || given.clone()));
        let owner = guard.owner_account_id().await.unwrap();
        let key = case["key"].as_str().unwrap();
        let (assignee, verified) = guard.assignee_of(key).await.unwrap();
        let calls = said.calls.lock().unwrap().clone();
        let here = json!({ "owner": owner, "assignee": [assignee, verified], "calls": calls });
        if &here != there {
            let name = &case["name"];
            different.push(format!("{name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
}

/// Over the catalog: the effects identity is registered once, keeps to its bound and to the rules of
/// the person, and a call it may not make leaves its trail without being sent.
#[tokio::test]
async fn the_effects_identity_keeps_to_its_bound_and_to_the_rules() {
    let folder = std::env::temp_dir().join(format!("hub-effects-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let store = Store::open(&folder.join("hub.db")).unwrap();
    let (organization, owner, server, tool) = store
        .work(|sql| {
            let organization = sql.insert_organization("o", "O")?;
            let owner = sql.insert_user(NewUser {
                organization_id: &organization,
                email: "a@localhost",
                full_name: "A",
                password_hash: "",
                org_role: OrgRole::Owner,
            })?;
            let server = sql.insert_server(NewServer {
                user_id: &owner,
                slug: "atlassian-rovo",
                fields: vec![
                    ("display_name", "A".to_owned().into()),
                    ("transport", "http".to_owned().into()),
                    ("url", "https://mcp.atlassian.com/v1/mcp".to_owned().into()),
                ],
            })?;
            for name in ["getJiraIssue", "atlassianUserInfo", "deleteEverything"] {
                let fields = vec![("exposed_name", format!("a_{name}").into())];
                sql.insert_tool(&server, name, fields)?;
            }
            let mut tools = sql.tools_of_server(&server)?.into_iter();
            let tool = tools.find(|tool| tool.name == "getJiraIssue").unwrap().id;
            Ok::<_, hub_memory::Error>((organization, owner, server, tool))
        })
        .unwrap();
    let accounts = OAuthStore::new(folder.join("oauth"));
    let secrets = Arc::new(SecretResolver::default());
    let upstream = Arc::new(Upstream::new(&store, &owner, &accounts, &secrets));
    let trace = CallTrace {
        intent_id: Some("intent-1".to_owned()),
        ..CallTrace::default()
    };
    let tools = ServerTools::new(upstream.clone(), server.clone(), trace);
    let logged = || {
        let found = store.work(|sql| sql.tool_calls(&organization, Some(&owner), None, 10));
        found.unwrap()
    };
    let refused = async |name: &str| {
        let arguments = JsValue::from(&json!({ "key": "PAR-1" }));
        tools.call(name, arguments).await.unwrap_err()
    };

    // Without a machine of the person there is no identity.
    assert!(!tools.enabled("getJiraIssue"));
    assert_eq!(refused("getJiraIssue").await, ToolFailure::Denied);
    assert_eq!(logged()[0].denial_reason, "no_identity");

    store
        .work(|sql| sql.insert_machine(&owner, "here", "os", "1"))
        .unwrap();
    assert!(tools.enabled("GETJIRAISSUE"));
    assert!(tools.enabled("atlassianUserInfo"));
    // Outside the bound of the identity.
    assert_eq!(refused("deleteEverything").await, ToolFailure::Denied);
    let last = &logged()[0];
    assert_eq!(
        (
            last.decision.as_str(),
            last.denial_reason.as_str(),
            last.principal.as_deref(),
            last.intent_id.as_deref(),
            last.server_slug.as_str(),
        ),
        (
            "deny",
            "tool_off",
            Some("hub_effects"),
            Some("intent-1"),
            "atlassian-rovo"
        )
    );

    // What the person turns off takes effect in the next call.
    store
        .work(|sql| {
            sql.set_rule(NewRule {
                user_id: &owner,
                agent_id: None,
                resource_type: ResourceType::McpTool,
                resource_id: &tool,
                state: RuleState::Off,
                reason: "",
            })
        })
        .unwrap();
    assert!(!tools.enabled("getJiraIssue"));
    assert!(tools.enabled("atlassianUserInfo"));
    assert_eq!(refused("getJiraIssue").await, ToolFailure::Denied);

    store
        .work(|sql| sql.set_switch(ModuleId::Connections.definition().setting, false))
        .unwrap();
    assert!(!tools.enabled("atlassianUserInfo"));
    assert_eq!(refused("atlassianUserInfo").await, ToolFailure::Denied);
    assert_eq!(logged()[0].denial_reason, "no_identity");
    let identities = store.work(|sql| {
        let found = sql.run_profile_agent(&owner, RunProfileKind::HubEffects)?;
        let machines = sql.machines_of_user(&owner)?;
        let all = sql.agents_of_machine(&machines[0].id)?;
        Ok::<_, hub_memory::Error>((found.is_some(), all.len()))
    });
    // The identity is not one of the clients of the person.
    assert_eq!(identities.unwrap(), (true, 0));
    // Windows keeps the files of a database that is still closing.
    let _ = std::fs::remove_dir_all(folder);
}
