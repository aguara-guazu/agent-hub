//! The accounts and the task mirror of the assistants against providers that answer from a script.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, in_json};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse};
use hub_memory::assistants::jira::LiveIssue;
use hub_memory::assistants::portfolio::{Identities, SlackAccount};
use hub_memory::assistants::ports::{Accounts, TaskMirror};
use hub_memory::assistants::runtime::Mirror;
use hub_memory::assistants::slack::Slack;
use hub_memory::connectors::http::{Web, WebAnswer, WebRequest};
use hub_memory::projects::tasks::jira::normalize;
use hub_memory::schedules::daily::JiraGuard;
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Clock, Error, JobFailure, Reply};
use hub_store::Secret;
use serde_json::{Value, json};

const SLACK: &str = "11111111-1111-4111-8111-111111111111";
const JIRA: &str = "22222222-1111-4111-8111-111111111111";
const PROJECT: &str = "33333333-1111-4111-8111-111111111111";

#[derive(Default)]
struct World {
    now: AtomicI64,
    failing: AtomicBool,
    without_mcp: AtomicBool,
    sent: Mutex<Vec<(String, String)>>,
    asked: Mutex<u32>,
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl hub_memory::Switches for World {
    fn enabled(&self, _: ModuleId) -> bool {
        true
    }
    fn collaboration(&self) -> bool {
        true
    }
}

impl hub_memory::Signals for World {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

impl Web for World {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        let authorization = request.headers.iter().find(|(n, _)| *n == "Authorization");
        let authorization = authorization.map(|(_, v)| v.clone()).unwrap_or_default();
        let line = format!("{} {}", request.method, request.url);
        self.sent.lock().unwrap().push((line, authorization));
        let body = if request.url.ends_with("auth.test") {
            json!({ "ok": true, "team_id": "T1", "user_id": "U1" })
        } else if request.url.contains("conversations.info") {
            json!({ "ok": true, "channel": { "name": "equipo" } })
        } else {
            json!({ "accountId": "acc-1" })
        };
        let status = if self.failing.load(Ordering::SeqCst) {
            500
        } else {
            200
        };
        let body = body.to_string().into_bytes();
        Box::pin(async move {
            Ok(WebAnswer {
                status,
                headers: Vec::new(),
                body,
            })
        })
    }
}

impl JiraGuard for World {
    fn owner_account_id(&self) -> Reply<'_, Option<String>, Error> {
        *self.asked.lock().unwrap() += 1;
        Box::pin(async { Ok(Some("owner".to_owned())) })
    }
    fn assignee_of<'a>(&'a self, _: &'a str) -> Reply<'a, (Option<String>, bool), Error> {
        Box::pin(async { Ok((None, false)) })
    }
}

fn sent(world: &World) -> Vec<(String, String)> {
    std::mem::take(&mut *world.sent.lock().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn accounts_and_the_mirror_use_what_the_connections_hold() {
    let folder = std::env::temp_dir().join(format!("hub-ports-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let world = Arc::new(World::default());
    let mut context = context(&folder, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let secret = |value: Value| Secret::new(JsValue::from(&value));
    context
        .vault
        .save(SLACK, &secret(json!({ "token": "xoxb-synthetic" })))
        .unwrap();
    context
        .vault
        .save(
            JIRA,
            &secret(json!({ "email": "a@b.example", "token": "synthetic" })),
        )
        .unwrap();
    let store = Store::new(context);
    let web: Arc<dyn Web> = world.clone();
    let switches = world.clone();
    let accounts = Accounts::new(
        store.clone(),
        Arc::new(Slack::new(store.clone(), web.clone())),
        web,
        Some(world.clone()),
        Arc::new(move |module: &str| {
            module != "mcp" || !switches.without_mcp.load(Ordering::SeqCst)
        }),
    );

    let account = accounts.slack(SLACK).await.unwrap();
    let expected = SlackAccount {
        team: "T1".to_owned(),
        owner: "U1".to_owned(),
    };
    assert_eq!(account, Some(expected));
    assert_eq!(
        accounts.slack(JIRA).await.unwrap().map(|a| a.team),
        Some("T1".to_owned())
    );
    sent(&world);
    assert_eq!(accounts.slack(PROJECT).await.unwrap(), None);
    assert!(sent(&world).is_empty());

    let name = Some("equipo".to_owned());
    assert_eq!(accounts.channel_name(SLACK, "C1").await.unwrap(), name);
    assert_eq!(accounts.channel_name(SLACK, "C1").await.unwrap(), name);
    assert_eq!(
        sent(&world),
        [(
            "GET https://slack.com/api/conversations.info?channel=C1".to_owned(),
            "Bearer xoxb-synthetic".to_owned()
        )]
    );
    world.now.fetch_add(300_001, Ordering::SeqCst);
    world.failing.store(true, Ordering::SeqCst);
    assert_eq!(accounts.channel_name(SLACK, "C1").await.unwrap(), None);
    world.failing.store(false, Ordering::SeqCst);
    assert_eq!(accounts.channel_name(SLACK, "C1").await.unwrap(), None);
    world.now.fetch_add(60_001, Ordering::SeqCst);
    assert_eq!(accounts.channel_name(SLACK, "C1").await.unwrap(), name);
    assert_eq!(sent(&world).len(), 2);

    let site = "https://acme.atlassian.net/browse/x";
    let found = accounts.jira_for(JIRA, site).await.unwrap();
    assert_eq!(found, Some("acc-1".to_owned()));
    assert_eq!(
        sent(&world),
        [(
            "GET https://acme.atlassian.net/rest/api/3/myself".to_owned(),
            "Basic YUBiLmV4YW1wbGU6c3ludGhldGlj".to_owned()
        )]
    );
    for elsewhere in [
        "http://acme.atlassian.net",
        "https://atlassian.net.example.com",
        "https://u@acme.atlassian.net",
        "not an address",
    ] {
        assert_eq!(accounts.jira_for(JIRA, elsewhere).await.unwrap(), None);
    }
    assert_eq!(
        accounts
            .jira_for(SLACK, "https://acme.atlassian.net")
            .await
            .unwrap(),
        None
    );
    assert!(sent(&world).is_empty());

    world.without_mcp.store(true, Ordering::SeqCst);
    assert_eq!(accounts.jira().await.unwrap(), None);
    world.without_mcp.store(false, Ordering::SeqCst);
    let owner = Some("owner".to_owned());
    assert_eq!(accounts.jira().await.unwrap(), owner);
    assert_eq!(accounts.jira().await.unwrap(), owner);
    assert_eq!(*world.asked.lock().unwrap(), 1);

    let path = in_json(&folder);
    let project = format!(
        "INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES('{PROJECT}','project','P','{{\"jira_project_key\":\"OPS\",\"folder\":\"{path}\"}}','2026-09-01T00:00:00.000Z','2026-09-01T00:00:00.000Z')"
    );
    write(&db, move |sql| Ok(sql.query(&project, &[]).map(drop)?))
        .await
        .unwrap();
    let raw = parse(r#"{ "key": "OPS-7", "fields": { "summary": "Desde Jira", "status": { "name": "In Progress" } } }"#).unwrap();
    let issue = normalize(&raw, Some("https://acme.atlassian.net")).unwrap();
    let issues = [LiveIssue {
        issue,
        remote: true,
    }];
    let mirror = TaskMirror {
        store: store.clone(),
    };
    mirror.jira(PROJECT, &issues).await.unwrap();
    let rows = store
        .read(|sql| {
            let query = "SELECT project_id,external_key,title,updated_by FROM tasks";
            jsons(&sql.query(query, &[])?)
        })
        .await
        .unwrap();
    let expected = json!([{ "project_id": PROJECT, "external_key": "OPS-7", "title": "Desde Jira", "updated_by": "assistant:jira-sync" }]);
    assert_eq!(rows.to_serde(), expected);
    db.close();
    std::fs::remove_dir_all(&folder).unwrap();
}
