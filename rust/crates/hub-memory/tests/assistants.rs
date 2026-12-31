//! The assistant profiles, bindings and inbox of this crate and of 1.0.3 over the same memory rows.
//! Needs `node`, `git` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, repository};
use hub_contracts::assistants::{PORTFOLIO_POLICY, PROFILE};
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, iso_string, parse, parse_date, stringify};
use hub_memory::assistants::inbox::{self, Listing, View};
use hub_memory::assistants::portfolio::{self, Identities, Origins, SlackAccount};
use hub_memory::assistants::{settings, teams};
use hub_memory::schedules::git::InstalledGit;
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Clock, Error, Reply};
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    identity: Mutex<Value>,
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

impl World {
    fn named(&self, table: &str, key: &str) -> Option<String> {
        let identity = self.identity.lock().unwrap();
        identity[table][key].as_str().map(str::to_owned)
    }
}

impl Identities for World {
    fn slack<'a>(&'a self, connector: &'a str) -> Reply<'a, Option<SlackAccount>, Error> {
        let account = self.identity.lock().unwrap()["slack"][connector].clone();
        Box::pin(async move {
            Ok(account["team"].as_str().map(|team| SlackAccount {
                team: team.to_owned(),
                owner: account["owner"].as_str().unwrap().to_owned(),
            }))
        })
    }
    fn jira(&self) -> Reply<'_, Option<String>, Error> {
        let account = self.identity.lock().unwrap()["jira"].clone();
        Box::pin(async move {
            if account == "error" {
                return Err(Error::Refused(hub_contracts::ContractError::internal()));
            }
            Ok(account.as_str().map(str::to_owned))
        })
    }
    fn channel_name<'a>(
        &'a self,
        _: &'a str,
        channel: &'a str,
    ) -> Reply<'a, Option<String>, Error> {
        let name = self.named("names", channel);
        Box::pin(async { Ok(name) })
    }
    fn jira_for<'a>(&'a self, connector: &'a str, _: &'a str) -> Reply<'a, Option<String>, Error> {
        let account = self.named("jira_for", connector);
        Box::pin(async { Ok(account) })
    }
}

fn answered(done: Result<JsValue, Error>) -> JsValue {
    match done {
        Ok(value) => value,
        Err(Error::Refused(error)) => {
            JsValue::from(&json!({ "error": error.message, "status": error.status }))
        }
        Err(error) => panic!("{error}"),
    }
}

fn said(value: Value) -> JsValue {
    JsValue::from(&value)
}

async fn run(
    store: &Store,
    world: &Arc<World>,
    origins: &Origins,
    step: &Value,
) -> Result<JsValue, Error> {
    let db = &store.context.db;
    let now = world.now.load(Ordering::SeqCst);
    let at = iso_string(now).unwrap_or_default();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    if let Some(time) = step["clock"].as_str() {
        world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
    } else if let Some(query) = step["sql"].as_str() {
        let query = query.to_owned();
        write(db, move |sql| Ok(sql.query(&query, &[]).map(drop)?)).await?;
    } else if let Some(query) = step["dump"].as_str() {
        let query = query.to_owned();
        return write(db, move |sql| jsons(&sql.query(&query, &[])?)).await;
    } else if let Some(identity) = step.get("identities") {
        *world.identity.lock().unwrap() = identity.clone();
    } else if let Some(project) = step.get("settings") {
        let project = text(project);
        return write(
            db,
            move |sql| Ok(settings::settings(sql, &project)?.to_js()),
        )
        .await;
    } else if step.get("projects").is_some() {
        return write(db, settings::projects).await;
    } else if let Some(asked) = step.get("save") {
        let config = PROFILE.parse(Some(&asked["config"]))?;
        let version = asked["version"].as_f64().unwrap();
        let (stored, _) = settings::save(
            store,
            world.clone(),
            &text(&asked["project"]),
            config,
            version,
        )
        .await?;
        return Ok(stored.to_js());
    } else if step.get("policy").is_some() {
        let policy = write(db, portfolio::read_policy).await?;
        return Ok(said(
            json!({ "version": policy.version as i64, "config": policy.config }),
        ));
    } else if let Some(asked) = step.get("set_policy") {
        let config = PORTFOLIO_POLICY.parse(Some(&asked["config"]))?;
        let version = asked["version"].as_f64().unwrap();
        let done = write(db, move |sql| {
            settings::set_policy(sql, &config, version, now)
        })
        .await?;
        let policy = done.policy;
        return Ok(said(
            json!({ "version": policy.version as i64, "config": policy.config }),
        ));
    } else if step.get("homebrew").is_some() {
        let mut changed = settings::reconcile_homebrew(store).await?;
        changed.sort();
        return Ok(said(json!(changed)));
    } else if let Some(asked) = step.get("discover") {
        let connections = asked["connections"] == true;
        let found =
            portfolio::discover_bindings(store, world.as_ref(), origins, connections).await?;
        if asked["moved"] == true {
            let query = "UPDATE assistant_profiles SET version=version+1";
            write(db, move |sql| Ok(sql.query(query, &[]).map(drop)?)).await?;
        }
        let mut stored = Vec::new();
        for binding in &found {
            let asked = binding.clone();
            if write(db, move |sql| settings::bind(sql, &asked)).await? {
                stored.push(binding.project.clone());
            }
        }
        let found: Vec<Value> = found
            .iter()
            .map(|b| json!({ "id": b.project, "version": b.version as i64, "previous": b.previous, "bindings": b.bindings }))
            .collect();
        return Ok(said(json!({ "found": found, "stored": stored })));
    } else if let Some(asked) = step.get("require") {
        let project = text(&asked["project"]);
        let delegates = asked["delegates"] == true;
        write(db, move |sql| {
            teams::require_resident_project(sql, &project, delegates)
        })
        .await?;
    } else if let Some(asked) = step.get("inbox").or_else(|| step.get("totals")) {
        let asked = asked.clone();
        let listed = step.get("inbox").is_some();
        return write(db, move |sql| {
            let listing = Listing {
                project: asked["project"].as_str(),
                view: match asked["view"].as_str() {
                    Some("attention") => View::Attention,
                    Some("history") => View::History,
                    _ => View::All,
                },
                search: asked["search"].as_str().unwrap(),
                now: &at,
                jira: asked["jira"] == true,
            };
            if !listed {
                return inbox::inbox_totals(sql, &listing);
            }
            let limit = asked["limit"].as_f64().unwrap();
            let offset = asked["offset"].as_f64().unwrap();
            let weights = JsValue::Object(Vec::new());
            let rows = inbox::inbox(sql, &listing, weights, limit, offset)?;
            Ok(JsValue::Array(rows))
        })
        .await;
    } else {
        let asked = step["conversation"].clone();
        return write(db, move |sql| {
            let project = asked["project"].as_str().unwrap();
            let case = asked["case"].as_str();
            inbox::conversation(sql, project, case, &at, asked["jira"] == true)
        })
        .await;
    }
    Ok(JsValue::Null)
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    let store = Store::new(context);
    let origins = Origins::new(Arc::new(InstalledGit), world.clone());
    let mut answers = Vec::new();
    for step in steps {
        let done = run(&store, &world, &origins, step).await;
        answers.push(stringify(&answered(done)));
    }
    db.close();
    answers
}

async fn compare(steps: &[Value], folder: &Path, zone: &str) {
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistants-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("TZ", zone)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| stringify(&parse(line).unwrap()))
        .collect();
    let ours = ours(&mine, steps).await;
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "{zone}, line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
}

fn id(number: u32) -> String {
    let n = number.to_string();
    let n = n.repeat(8);
    format!("{}-1111-4111-8111-111111111111", &n[..8])
}

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn project(number: u32, title: &str, data: Value) -> Value {
    sql(format!(
        "INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES('{}','project','{title}','{data}','2026-09-01T00:00:00.000Z','2026-09-01T00:00:00.000Z')",
        id(number)
    ))
}

fn connector(name: &str, provider: &str, config: Value, projects: &[u32]) -> Value {
    let projects: Vec<String> = projects.iter().map(|n| id(*n)).collect();
    sql(format!(
        "INSERT INTO connectors(id,provider,name,config,project_ids,enabled) VALUES('{name}','{provider}','{name}','{config}','{}',1)",
        json!(projects)
    ))
}

fn case(name: &str, project: u32, kind: &str, score: u32, state: &str, source: Value) -> Value {
    let evidence = json!([{ "id": "v", "remote": true }]);
    sql(format!(
        "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,revision,updated_at,notify_after) VALUES('{name}','{}','{kind}/{name}','{kind}','Asunto {name}',{score},'Motivo {name}','{state}','{source}','{evidence}','f','borrador',1,'2026-09-06T10:00:00.000Z','2026-09-06T10:00:00.000Z')",
        id(project)
    ))
}

const PROFILES: &str = "SELECT project_id,config,version,last_scan,last_error,source_overrides FROM assistant_profiles ORDER BY project_id";
const CASES: &str = "SELECT id,state,draft,revision,fingerprint,source,score,reason FROM assistant_cases ORDER BY id";
const WORK: &str = "SELECT id,state,scope FROM assistant_work ORDER BY id";
const CURSORS: &str =
    "SELECT project_id,source_key FROM assistant_source_cursors ORDER BY project_id,source_key";

fn dumps() -> Vec<Value> {
    [PROFILES, CASES, WORK, CURSORS]
        .iter()
        .map(|query| json!({ "dump": query }))
        .collect()
}

fn open_work(name: &str, project: u32, state: &str) -> Value {
    sql(format!(
        "INSERT INTO assistant_work(id,project_id,request_key,role,objective,state,scope,updated_at) VALUES('{name}','{}','{name}','pm','o','{state}','{{\"version\":0}}','2026-09-05T00:00:00.000Z')",
        id(project)
    ))
}

fn steps(checkout: &str) -> Vec<Value> {
    let watch = |connector: &str, channel: &str| json!({ "connector_id": connector, "channel": channel, "owner": "U11", "team": "T11", "colleagues": [] });
    let slack = "aaaaaaaa-1111-4111-8111-111111111111";
    let shared = "bbbbbbbb-1111-4111-8111-111111111111";
    let tracker = "cccccccc-1111-4111-8111-111111111111";
    let accounts = json!({ "team": "T11", "owner": "U11" });
    let mut steps = vec![
        json!({ "clock": "2026-09-06T15:00:00.000Z" }),
        sql(r#"INSERT INTO assistant_portfolio_policy(singleton,value) VALUES(1,'{"version":2,"config":{"timezone":"America/Santiago","threshold":4}}')"#.to_owned()),
        json!({ "policy": true }),
        project(1, "Álamo Norte", json!({ "cliente": "Álamo", "jira_site_url": "https://a.atlassian.net/", "jira_project_key": "OPS" })),
        project(2, "Beta", json!({ "slack_channel": "https://x.slack.com/archives/C0BETA", "folders": [checkout, "relativa", "/no/existe"], "repo_url": "git@github.com:acme/beta-extra.git", "repo": "../x/.." })),
        project(3, "Casera", json!({ "homebrew": true })),
        project(4, "Guardado", json!({ "memory_state": "archived" })),
        project(5, "Archivado", json!({})),
        project(6, "Fundido", json!({ "merged_into": id(1) })),
        project(7, "Delta", json!({ "remote_processing": false })),
        sql(format!("INSERT INTO project_archive_state(project_id,archived_at,version) VALUES('{}','2026-09-01T00:00:00.000Z',1)", id(5))),
        connector(slack, "slack", json!({ "channel_ids": ["C0BETA", "C0ALAMO", "C0NADIE", "C0LINK", "malo"] }), &[]),
        connector(shared, "slack", json!({ "channel_ids": ["C0SOLO"] }), &[7]),
        connector(tracker, "jira", json!({ "site_url": "https://a.atlassian.net" }), &[2]),
        sql(format!("INSERT INTO entities(id,kind,title,data) VALUES('h1','message','Hilo','{}')", json!({ "channel": "C0LINK" }))),
        sql(format!("INSERT INTO sources(id,entity_id,provider,account,external_id,connector_id) VALUES('s1','h1','slack','a','x','{slack}')")),
        sql(format!("INSERT INTO links(id,from_id,to_id,type) VALUES('l1','h1','{}','project')", id(7))),
        sql(format!("INSERT INTO project_repositories(id,project_id,repo_path,canonical_remote_url,default_branch,allowed_branches) VALUES('r1','{}','/r','https://github.com/acme/beta','main','[]')", id(2))),
        json!({ "settings": id(1) }),
        json!({ "settings": id(5) }),
        json!({ "settings": id(4) }),
        json!({ "settings": id(9) }),
        json!({ "settings": "no" }),
        json!({ "projects": true }),
    ];
    for number in [2, 3, 6, 7] {
        steps.push(json!({ "settings": id(number) }));
    }
    steps.extend(dumps());
    for connections in [false, true] {
        steps.push(json!({ "identities": { "slack": { slack: accounts, shared: accounts }, "names": { "C0ALAMO": "ext-alamo-norte" }, "jira": "error", "jira_for": { tracker: "acct-7" } } }));
        steps.push(json!({ "discover": { "connections": connections } }));
        steps.extend(dumps());
    }
    steps.push(json!({ "identities": { "slack": { slack: accounts }, "names": { "C0ALAMO": "ext-alamo-norte" }, "jira": "acct-1" } }));
    steps.push(json!({ "discover": { "connections": true } }));
    steps.extend(dumps());
    let save = |number: u32, config: Value, version: u32| json!({ "save": { "project": id(number), "config": config, "version": version } });
    let base = |extra: Value| {
        let mut config = json!({ "active": true, "timezone": "America/Santiago" });
        for (key, value) in extra.as_object().unwrap() {
            config[key] = value.clone();
        }
        config
    };
    steps.extend([
        case("s1", 1, "slack", 9, "open", json!({ "channel": "C0ALAMO", "connector_id": slack, "team": "T11", "question": true, "remote": true })),
        case("p1", 1, "pr", 6, "open", json!({ "repo": "acme/alamo", "url": "u" })),
        case("m1", 1, "meeting", 3, "handled", json!({ "downstream": ["x"] })),
        open_work("w1", 1, "queued"),
        open_work("w2", 1, "running"),
        open_work("w3", 1, "done"),
        sql(format!("INSERT INTO assistant_source_cursors(project_id,source_key,scanned_at) VALUES('{}','gh/x','2026-09-06T14:00:00.000Z')", id(1))),
        save(5, base(json!({})), 0),
        save(9, base(json!({})), 0),
        save(1, base(json!({})), 99),
    ]);
    // A save that is refused leaves no profile of a project that had none.
    steps.push(sql(format!(
        "INSERT INTO entities(id,kind,title,data) VALUES('{}','project','Nuevo','{{}}')",
        id(8)
    )));
    steps.push(save(
        8,
        base(json!({ "slack": [watch(shared, "C0BETA")] })),
        0,
    ));
    steps.extend(dumps());
    // The version of project 1 depends on what discovery stored.
    for version in 0..5 {
        steps.push(save(1, base(json!({ "jira_assignee_scope": "project", "slack": [watch(slack, "C0ALAMO")], "github_repos": ["acme/alamo"] })), version));
    }
    steps.extend(dumps());
    for version in 0..8 {
        steps.push(save(
            2,
            base(json!({ "slack": [watch(slack, "C0ALAMO")] })),
            version,
        ));
        steps.push(save(
            7,
            base(json!({ "slack": [watch(shared, "C0BETA")] })),
            version,
        ));
        steps.push(save(
            2,
            base(json!({ "slack": [watch(slack, "C0ALAMO"), watch(slack, "C0ALAMO")] })),
            version,
        ));
    }
    for version in 0..6 {
        steps.push(save(1, base(json!({ "jira_assignee_scope": "mine", "slack": [watch(slack, "C0ALAMO")], "github_repos": ["acme/alamo"], "style": "corto" })), version));
    }
    steps.extend([
        case("q1", 1, "pr", 6, "open", json!({ "repo": "acme/alamo" })),
        open_work("w4", 1, "running"),
        open_work("w5", 1, "blocked"),
        sql(format!("INSERT INTO assistant_source_cursors(project_id,source_key,scanned_at) VALUES('{}','gh/y','2026-09-06T14:00:00.000Z')", id(1))),
    ]);
    for (scope, style) in [("project", "corto"), ("project", "largo")] {
        for version in 0..10 {
            steps.push(save(1, base(json!({ "jira_assignee_scope": scope, "slack": [watch(slack, "C0ALAMO")], "github_repos": ["acme/alamo"], "style": style })), version));
        }
        steps.extend(dumps());
    }
    steps.extend([
        sql(format!(
            "UPDATE entities SET data='{{\"homebrew\":true}}' WHERE id='{}'",
            id(2)
        )),
        json!({ "require": { "project": id(2), "delegates": false } }),
        json!({ "homebrew": true }),
        json!({ "homebrew": true }),
        sql(format!(
            "UPDATE entities SET data='{{}}' WHERE id='{}'",
            id(2)
        )),
        json!({ "homebrew": true }),
    ]);
    steps.extend(dumps());
    steps.extend([
        json!({ "homebrew": true }),
        sql(format!(
            "UPDATE entities SET data='{{}}' WHERE id='{}'",
            id(3)
        )),
        json!({ "homebrew": true }),
        sql(format!(
            "UPDATE entities SET data='{{\"homebrew\":1}}' WHERE id='{}'",
            id(1)
        )),
        json!({ "homebrew": true }),
    ]);
    steps.extend(dumps());
    steps.extend([
        sql(format!(
            "UPDATE entities SET data='{{}}' WHERE id='{}'",
            id(1)
        )),
        json!({ "homebrew": true }),
    ]);
    steps.extend(dumps());
    let policy = |extra: Value, version: u32| {
        let mut config = json!({ "timezone": "America/Santiago", "threshold": 4 });
        for (key, value) in extra.as_object().unwrap() {
            config[key] = value.clone();
        }
        json!({ "set_policy": { "config": config, "version": version } })
    };
    steps.extend([
        policy(json!({}), 7),
        policy(json!({}), 2),
        sql("INSERT INTO assistant_notice_days(item_id,local_day,presentations,last_at) VALUES('n1','2026-09-06',2,'2026-09-06T14:00:00.000Z'),('n2','2026-09-06',1,'2026-09-06T14:00:00.000Z')".to_owned()),
        policy(json!({ "notifications": { "daily_limit": 2 } }), 2),
        json!({ "dump": "SELECT item_id,capped_at FROM assistant_notice_days ORDER BY item_id" }),
        case("k1", 2, "contract", 7, "open", json!({ "contract_id": "c", "due_at": "2026-10-01", "url": "n" })),
        policy(json!({ "notifications": { "daily_limit": 2 }, "threshold": 6, "night_work": false }), 3),
        policy(json!({ "threshold": 6, "notion_contracts": { "database": "0123456789abcdef0123456789abcdef" } }), 4),
        json!({ "policy": true }),
    ]);
    steps.extend(dumps());
    for number in [1, 2, 3, 4, 5, 6, 7, 9] {
        for delegates in [false, true] {
            steps.push(json!({ "require": { "project": id(number), "delegates": delegates } }));
        }
    }
    steps.push(sql("INSERT OR REPLACE INTO settings(key,value) VALUES('ai','{\"remote_processing_enabled\":true}')".to_owned()));
    for number in [1, 2, 7] {
        steps.push(json!({ "require": { "project": id(number), "delegates": true } }));
    }
    let verified = |account: &str, key: Value| json!({ "jira_verification": "verified", "assignee_account_id": account, "jira_scope_key": key, "jira_scope_site": "https://a.atlassian.net/", "url": "u", "issue_key": "OPS-1", "task_id": "t", "remote": true });
    steps.extend([
        sql("DELETE FROM assistant_cases".to_owned()),
        sql(format!("UPDATE assistant_profiles SET config=json_set(config,'$.jira_owner','me','$.jira_assignee_scope','mine') WHERE project_id='{}'", id(1))),
        case("j1", 1, "jira", 8, "open", verified("me", json!("OPS"))),
        case("j2", 1, "jira", 8, "open", verified("other", json!(null))),
        case("j3", 1, "jira", 5, "open", json!({ "jira_verification": "unavailable", "url": "u" })),
        case("j4", 1, "jira", 5, "closed", verified("me", json!("OPS"))),
        case("j5", 2, "jira", 7, "uncertain", json!({})),
        case("k2", 2, "contract", 7, "open", json!({ "contract_id": "c", "due_at": "2026-10-01", "url": "n" })),
        case("d1", 2, "slack", 9, "open", json!({ "dismissed": true })),
        case("s2", 2, "slack", 4, "sending", json!({ "question": true })),
        case("a1", 2, "slack", 4, "sending", json!({})),
        case("x1", 5, "slack", 9, "open", json!({})),
        case("x2", 4, "slack", 9, "open", json!({})),
        sql(format!("INSERT INTO assistant_source_cursors(project_id,source_key,scanned_at) VALUES('{}','jira/verified','2026-09-06T14:50:00.000Z') ON CONFLICT DO UPDATE SET scanned_at=excluded.scanned_at", id(1))),
        sql(format!("UPDATE entities SET data=json_set(data,'$.notion_contracts',json('{}')) WHERE id='{}'", json!({ "status": "verified", "verified_at": "2026-09-06T14:30:00.000Z", "items": [{ "id": "c", "end": "2026-10-01" }] }), id(2))),
        sql(format!("INSERT INTO assistant_messages(project_id,case_id,role,body,evidence,created_at) VALUES('{0}',NULL,'owner','hola','[]','2026-09-06T14:00:00.000Z'),('{0}','j1','secretary','ok','[{{\"id\":\"v\"}}]','2026-09-06T14:00:00.000Z')", id(1))),
    ]);
    for minutes in [
        "2026-09-06T15:00:00.000Z",
        "2026-09-06T15:20:00.000Z",
        "2026-09-06T16:00:00.000Z",
    ] {
        steps.push(json!({ "clock": minutes }));
        for jira in [true, false] {
            for view in ["attention", "history", "all"] {
                let listing = json!({ "project": null, "view": view, "search": "", "jira": jira, "limit": 300, "offset": 0 });
                steps.push(json!({ "inbox": listing }));
                steps.push(json!({ "totals": listing }));
            }
            for (case, number) in [("j1", 1), ("j3", 1), ("k2", 2), ("nada", 2)] {
                steps.push(json!({ "conversation": { "project": id(number), "case": case, "jira": jira } }));
            }
            steps.push(json!({ "conversation": { "project": id(1), "case": null, "jira": jira } }));
        }
    }
    let narrow = json!({ "project": id(1), "view": "all", "search": "ASUNTO j", "jira": true, "limit": 2, "offset": 1 });
    steps.push(json!({ "inbox": narrow }));
    steps.push(json!({ "totals": narrow }));
    steps.extend(edges());
    steps
}

/// Delegation reads what the history of a project may share: each project is private through one
/// thing only, its flag written as text, and one has nothing private of its own.
fn shared_history() -> Vec<Value> {
    let private = json!({ "remote_processing": "false" });
    let entity = |name: &str, data: &Value| {
        sql(format!(
            "INSERT INTO entities(id,kind,title,data) VALUES('{name}','note','{name}','{data}')"
        ))
    };
    let link = |from: &str, to: &str, kind: &str| {
        sql(format!(
            "INSERT INTO links(id,from_id,to_id,type) VALUES('{from}-{kind}','{from}','{to}','{kind}')"
        ))
    };
    let mut steps = vec![
        project(20, "Propio", private.clone()),
        project(21, "Con nota", json!({})),
        project(23, "Con origen", json!({})),
        project(24, "Con conexion", json!({})),
        project(25, "Sin nada", json!({})),
        entity("hn1", &private),
        link("hn1", &id(21), "project"),
        entity("hn2", &json!({})),
        entity("hn3", &private),
        link("hn2", &id(23), "project"),
        link("hn2", "hn3", "derived_from"),
        connector("privada", "drive", private.clone(), &[24]),
        entity("hn4", &json!({})),
        link("hn4", &id(25), "project"),
        // Private evidence of the conversation of another project.
        sql(format!(
            "INSERT INTO assistant_messages(project_id,case_id,role,body,evidence,created_at) VALUES('{}',NULL,'owner','b','[{{\"remote\":false}}]','2026-09-06T14:00:00.000Z')",
            id(20)
        )),
    ];
    for number in [20, 21, 23, 24, 25] {
        steps.push(json!({ "settings": id(number) }));
        steps.push(json!({ "require": { "project": id(number), "delegates": true } }));
    }
    steps
}

/// The edges of who may be followed: an archived project, delegation with remote processing off,
/// flags written as text, and the sources a saved profile no longer watches.
fn edges() -> Vec<Value> {
    let slack = "aaaaaaaa-1111-4111-8111-111111111111";
    let watch = json!({ "connector_id": slack, "channel": "C0ALAMO", "owner": "U11", "team": "T11", "colleagues": [] });
    let save = |number: u32, extra: Value, version: u32| {
        let mut config = json!({ "active": true, "timezone": "America/Santiago" });
        for (key, value) in extra.as_object().unwrap() {
            config[key] = value.clone();
        }
        json!({ "save": { "project": id(number), "config": config, "version": version } })
    };
    let seen = |channel: &str, connector: &str, team: &str| json!({ "channel": channel, "connector_id": connector, "team": team });
    let mut steps = vec![
        save(4, json!({}), 0),
        sql(r#"INSERT OR REPLACE INTO settings(key,value) VALUES('ai','{"remote_processing_enabled":false}')"#.to_owned()),
    ];
    for number in [1, 2, 7] {
        steps.push(json!({ "require": { "project": id(number), "delegates": true } }));
    }
    steps.push(sql(r#"INSERT OR REPLACE INTO settings(key,value) VALUES('ai','{"remote_processing_enabled":true}')"#.to_owned()));
    steps.extend(shared_history());
    steps.extend([
        project(12, "Con texto", json!({ "homebrew": "true" })),
        project(13, "Sin texto", json!({ "homebrew": "false" })),
        json!({ "settings": id(12) }),
        json!({ "settings": id(13) }),
        json!({ "require": { "project": id(12), "delegates": false } }),
        json!({ "require": { "project": id(13), "delegates": false } }),
        json!({ "homebrew": true }),
        sql("DELETE FROM assistant_cases".to_owned()),
        case("e1", 1, "slack", 5, "open", seen("C0ALAMO", slack, "T11")),
        case("e2", 1, "slack", 5, "open", seen("C0ALAMO", "otra", "T11")),
        case("e3", 1, "slack", 5, "open", seen("C0ALAMO", slack, "T99")),
        case("e4", 1, "slack", 5, "open", seen("C0OTRO", slack, "T11")),
        case("e5", 1, "contract", 5, "open", json!({ "contract_id": "c" })),
        sql(format!(
            "UPDATE entities SET data=json_set(data,'$.notion_contracts',json('{{}}')) WHERE id='{}'",
            id(1)
        )),
    ]);
    for version in 0..30 {
        steps.push(save(
            1,
            json!({ "slack": [watch], "style": "de borde", "notion_project": "0123456789abcdef0123456789abcdef" }),
            version,
        ));
    }
    steps.extend(dumps());
    steps.push(json!({ "dump": format!("SELECT data FROM entities WHERE id='{}'", id(1)) }));
    // Bindings found for a profile that another session saved meanwhile are not stored.
    steps.push(connector(
        "dddddddd-1111-4111-8111-111111111111",
        "jira",
        json!({ "site_url": "https://a.atlassian.net" }),
        &[1],
    ));
    steps.push(json!({ "identities": { "slack": {}, "names": {}, "jira": "acct-9" } }));
    steps.push(json!({ "discover": { "connections": true, "moved": true } }));
    steps.extend(dumps());
    steps
}

fn git(folder: &Path, args: &[&str]) {
    let done = Command::new("git")
        .args(args)
        .current_dir(folder)
        .status()
        .unwrap();
    assert!(done.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn profiles_bindings_and_inbox_match() {
    let folder = std::env::temp_dir().join(format!("hub-assistants-{}", uuid::Uuid::new_v4()));
    let checkout = folder.join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    git(&checkout, &["init", "-q"]);
    git(
        &checkout,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/from-folder.git",
        ],
    );
    let steps = steps(checkout.to_str().unwrap());
    compare(&steps, &folder, "America/Argentina/Buenos_Aires").await;
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn working_hours() {
    use hub_memory::assistants::clock::local_clock;
    let profile = |start: &str, end: &str, zone: &str| json!({ "timezone": zone, "start": start, "end": end, "weekdays": [1, 5] });
    let mut cases = Vec::new();
    for (start, end) in [("09:00", "18:00"), ("22:00", "06:00")] {
        for zone in ["America/Santiago", "Europe/Madrid", "Asia/Kolkata"] {
            for hour in 0..24 * 10 {
                let at = parse_date("2026-09-04T00:30:00.000Z").unwrap() + hour * 3_600_000;
                cases.push((profile(start, end, zone), at));
            }
        }
    }
    let program = "import { readFileSync } from 'node:fs'; const { localClock } = await import(process.env.CONTRACTS); \
                   for (const [p, at] of JSON.parse(readFileSync(process.env.CASES, 'utf8'))) \
                   console.log(JSON.stringify(localClock(p, new Date(at))))";
    let contracts = repository().join("packages/memory/dist/assistants/contracts.js");
    let given = std::env::temp_dir().join(format!("hub-hours-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&given, serde_json::to_string(&cases).unwrap()).unwrap();
    let output = Command::new("node")
        .args(["--input-type=module", "-e", program])
        .env(
            "CONTRACTS",
            url::Url::from_file_path(contracts).unwrap().as_str(),
        )
        .env("CASES", &given)
        .output()
        .unwrap();
    std::fs::remove_file(given).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = String::from_utf8(output.stdout).unwrap();
    let ours = cases.iter().map(|(profile, at)| {
        let clock = local_clock(profile, *at).unwrap();
        json!({ "working": clock.working, "date": clock.date }).to_string()
    });
    assert!(ours.eq(expected.lines()));
}
