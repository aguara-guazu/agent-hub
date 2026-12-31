//! The microtasks of the assistants against 1.0.3, with real repositories and the real sandbox.
//! Needs `node`, `git` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::{context, fixtures, in_json, repository};
use hub_contracts::ContractError;
use hub_contracts::assistants::PROFILE;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::attention::{Desk, Exclude};
use hub_memory::assistants::jira::{LiveEvidence, Status};
use hub_memory::assistants::model::{AgentModel, Expected, Turn};
use hub_memory::assistants::slack::Channel;
use hub_memory::assistants::work::{Job, WorkQueue};
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Cancel, CancelHandle, Clock, Error, Reply};
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    contracts_off: AtomicBool,
    script: Mutex<HashMap<String, VecDeque<Value>>>,
    calls: Mutex<Vec<Value>>,
    abort: Mutex<Option<CancelHandle>>,
    /// Where an answer of the model writes what happened while it was thinking.
    db: Mutex<Option<hub_store::Database>>,
}

impl World {
    fn call(&self, name: &str, value: Value) {
        self.calls.lock().unwrap().push(json!([name, value]));
    }

    fn next(&self, name: &str, fallback: Value) -> Result<Value, Error> {
        let next = self
            .script
            .lock()
            .unwrap()
            .get_mut(name)
            .and_then(VecDeque::pop_front);
        let value = next.unwrap_or(fallback);
        match value["fail"].as_str() {
            Some(message) => Err(ContractError::new(500, message.to_owned()).into()),
            None => Ok(value),
        }
    }

    fn list(&self, name: &str) -> Result<Vec<JsValue>, Error> {
        let found = self.next(name, json!([]))?;
        Ok(found
            .as_array()
            .into_iter()
            .flatten()
            .map(JsValue::from)
            .collect())
    }
}

impl Clock for World {
    fn now_ms(&self) -> i64 {
        parse_date("2026-09-06T15:00:00.000Z").unwrap()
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

impl AgentModel for World {
    fn run<'a>(&'a self, turn: Turn<'a>, _: &'a Cancel) -> Reply<'a, JsValue, Error> {
        Box::pin(async move {
            let citations = match &turn.expected {
                Expected::Assessment { citations } | Expected::Work { citations } => {
                    citations.clone()
                }
                Expected::Edits | Expected::Chat => Vec::new(),
            };
            self.call(
                "model",
                json!({
                    "role": turn.role, "project": turn.project, "prompt": turn.prompt,
                    "input": turn.input.to_serde(), "citations": citations,
                    "remoteAllowed": turn.remote_allowed,
                    "worktree": turn.worktree.map(|w| w.to_string_lossy().into_owned()),
                    "team": turn.team, "owner": turn.owner,
                }),
            );
            let answer = self.next("model", json!({ "fail": "sin respuesta" }))?;
            if let Some(query) = answer["meanwhile"].as_str() {
                let db = self.db.lock().unwrap().clone().unwrap();
                let query = query.to_owned();
                write(&db, move |sql| Ok(sql.query(&query, &[]).map(drop)?)).await?;
            }
            if let Some(failure) = answer["then"].as_str() {
                return Err(ContractError::new(500, failure.to_owned()).into());
            }
            if answer["abort"] == true {
                self.abort.lock().unwrap().as_ref().unwrap().cancel();
                return Err(ContractError::new(500, "This operation was aborted").into());
            }
            Ok(JsValue::from(&answer))
        })
    }
}

impl Desk for World {
    fn lookup<'a>(
        &'a self,
        project: &'a str,
        query: &'a str,
        exclude: Exclude,
    ) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async move {
            self.call(
                "lookup",
                json!({ "project": project, "query": query, "jira": exclude.jira }),
            );
            self.list("lookup")
        })
    }

    fn channel<'a>(
        &'a self,
        _: &'a str,
        _: &'a Value,
        _: &'a Cancel,
    ) -> Reply<'a, Box<dyn Channel>, Error> {
        Box::pin(async { Err(ContractError::internal().into()) })
    }

    fn current<'a>(&'a self, _: &'a str, _: f64) -> Reply<'a, bool, Error> {
        Box::pin(async { Ok(true) })
    }

    fn live_evidence<'a>(
        &'a self,
        project: &'a str,
        case: &'a JsValue,
        question: &'a str,
        _: &'a Cancel,
    ) -> Reply<'a, LiveEvidence, Error> {
        Box::pin(async move {
            let kind = case
                .get("kind")
                .map(JsValue::to_serde)
                .unwrap_or(Value::Null);
            self.call(
                "live",
                json!({ "project": project, "kind": kind, "question": question }),
            );
            let none = json!({ "status": "not_applicable", "detail": "", "evidence": [] });
            let live = self.next("live", none)?;
            Ok(LiveEvidence {
                status: match live["status"].as_str().unwrap() {
                    "verified" => Status::Verified,
                    "not_visible" => Status::NotVisible,
                    "unavailable" => Status::Unavailable,
                    _ => Status::NotApplicable,
                },
                detail: live["detail"].as_str().unwrap().to_owned(),
                evidence: live["evidence"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(JsValue::from)
                    .collect(),
                remote: live["remote"].as_bool(),
                resolved: live["resolved"].as_bool(),
            })
        })
    }

    fn jira_enabled(&self) -> bool {
        true
    }

    fn contract_evidence<'a>(&'a self, _: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async move { self.list("contracts") })
    }

    fn contracts_enabled(&self) -> bool {
        !self.contracts_off.load(Ordering::SeqCst)
    }

    fn activities<'a>(&'a self, _: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async move { self.list("activities") })
    }
}

async fn run(
    store: &Store,
    world: &Arc<World>,
    work: &WorkQueue,
    step: &Value,
) -> Result<JsValue, Error> {
    let db = &store.context.db;
    if let Some(query) = step["sql"].as_str() {
        let query = query.to_owned();
        write(db, move |sql| Ok(sql.query(&query, &[]).map(drop)?)).await?;
        return Ok(JsValue::Null);
    }
    if let Some(query) = step["dump"].as_str() {
        let query = query.to_owned();
        return write(db, move |sql| jsons(&sql.query(&query, &[])?)).await;
    }
    if let Some(on) = step["contracts"].as_bool() {
        world.contracts_off.store(!on, Ordering::SeqCst);
        return Ok(JsValue::Null);
    }
    let (handle, cancel) = Cancel::pair();
    *world.abort.lock().unwrap() = Some(handle);
    if let Some(asked) = step.get("enqueue") {
        let config = PROFILE.parse(Some(&asked["config"]))?;
        let job = &asked["job"];
        let job = Job {
            role: job["role"].as_str().unwrap(),
            objective: job["objective"].as_str().unwrap(),
            key: job["key"].as_str().unwrap(),
            case_id: job["caseId"].as_str(),
            child: job["child"] == true,
        };
        let project = asked["project"].as_str().unwrap();
        let row = work.enqueue(project, &config, 1.0, job, &cancel).await?;
        return Ok(row.unwrap_or(JsValue::Null));
    }
    if step["recover"] == true {
        work.recover().await?;
    } else if let Some(project) = step["estimates"].as_str() {
        return work.estimates(project).await;
    } else {
        let config = PROFILE.parse(Some(&step["next"]["config"]))?;
        let project = step["next"]["project"].as_str().unwrap();
        work.next(project, &config, 1.0, &cancel).await?;
    }
    Ok(JsValue::Null)
}

const NO_ID: &str = "00000000-0000-4000-8000-000000000000";

fn is_hex(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The keys of every object in order, and what each side draws or dates on its own blanked.
fn level(value: &Value, base: &str) -> Value {
    match value {
        Value::Array(items) => items.iter().map(|item| level(item, base)).collect(),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let entry = |key: &String| {
                let dated = matches!(key.as_str(), "updated_at" | "started_at" | "created_at");
                let drawn = (dated && map[key].is_string())
                    || (key == "lease_pid"
                        && map[key]
                            .as_f64()
                            .is_some_and(|pid| pid > 1.0 && pid != 999999999.0));
                let value = if drawn {
                    json!("*")
                } else {
                    level(&map[key], base)
                };
                (key.clone(), value)
            };
            Value::Object(keys.into_iter().map(entry).collect())
        }
        Value::String(text) => {
            let words: Vec<String> = text
                .split_inclusive(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .map(|word| {
                    let bare =
                        word.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                    let rest = &word[bare.len()..];
                    // The long texts are cut, also in the middle of one.
                    let whole = format!("{bare}{}", &NO_ID[bare.len().min(36)..]);
                    let random = bare.len() > 8
                        && uuid::Uuid::parse_str(&whole).is_ok()
                        && !bare.contains("-1111-4111-8111-");
                    let commit = is_hex(bare) && bare != base;
                    let temp = bare.starts_with("hub-verify-");
                    if random || commit || temp {
                        format!("*{rest}")
                    } else {
                        word.to_owned()
                    }
                })
                .collect();
            json!(words.concat())
        }
        value => value.clone(),
    }
}

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_AUTHOR_DATE", "2026-09-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-09-01T00:00:00Z")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A repository with the same commit on both sides. `autocrlf` is what its configuration says.
fn checkout(side: &Path, autocrlf: &str) -> String {
    let repo = side.join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::write(repo.join("file.txt"), "uno\ndos\ndos\n").unwrap();
    std::fs::write(repo.join("sub/other.txt"), "tres\n").unwrap();
    std::fs::write(repo.join("big.txt"), "x".repeat(56_000)).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("file.txt", repo.join("link.txt")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file("file.txt", repo.join("link.txt")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "core.autocrlf", autocrlf]);
    git(&repo, &["add", "."]);
    git(
        &repo,
        &[
            "-c",
            "user.name=a",
            "-c",
            "user.email=a@b",
            "commit",
            "-q",
            "-m",
            "base",
        ],
    );
    git(&repo, &["rev-parse", "HEAD"])
}

/// The steps of one side: `$REPO` and `$SIDE` are its own folders, inside a JSON text when they are
/// in a statement, and `$SHELL` is the side as a shell writes it.
fn placed(steps: &[Value], side: &Path) -> Vec<Value> {
    let repo = side.join("repo");
    let steps: Vec<Value> = steps
        .iter()
        .map(|step| match step["sql"].as_str() {
            Some(statement) => json!({ "sql": statement.replace("$REPO", &in_json(&repo)) }),
            None => step.clone(),
        })
        .collect();
    let text = serde_json::to_string(&steps)
        .unwrap()
        .replace("$SHELL", &for_a_shell(side))
        .replace("$REPO", &in_json(&repo))
        .replace("$SIDE", &in_json(side));
    serde_json::from_str(&text).unwrap()
}

fn for_a_shell(side: &Path) -> String {
    side.to_str().unwrap().replace('\\', "/")
}

fn line(value: &Value, side: &Path, base: &str) -> String {
    let once = in_json(side);
    let twice = in_json(Path::new(&once));
    let text = stringify(&JsValue::from(value))
        .replace(&twice, "$SIDE")
        .replace(&once, "$SIDE")
        .replace(&for_a_shell(side), "$SHELL");
    let text = stringify(&JsValue::from(&level(
        &parse(&text).unwrap().to_serde(),
        base,
    )));
    // On Linux what failed is told with its sandbox, where 1.0.3 lets the repository be written.
    let sandbox = r#"(?<=--bind \$SIDE/assistant-work/\* \$SIDE/assistant-work/\*) [^"]*"#;
    let sandbox = regress::Regex::new(sandbox).unwrap();
    sandbox.replace_all(&text, "")
}

async fn ours(side: &Path, steps: &[Value], base: &str) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(side, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    *world.db.lock().unwrap() = Some(db.clone());
    let store = Store::new(context);
    let work = WorkQueue::new(store.clone(), world.clone(), world.clone(), side.to_owned());
    let mut answers = Vec::new();
    for step in placed(steps, side) {
        *world.script.lock().unwrap() = step["script"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, queue)| (name.clone(), queue.as_array().unwrap().clone().into()))
            .collect();
        world.calls.lock().unwrap().clear();
        let answer = match run(&store, &world, &work, &step).await {
            Ok(value) => value.to_serde(),
            Err(Error::Refused(error)) => json!({ "error": error.message }),
            Err(error) => panic!("{error}"),
        };
        let calls = Value::Array(world.calls.lock().unwrap().clone());
        answers.push(line(
            &json!({ "answer": answer, "calls": calls }),
            side,
            base,
        ));
    }
    db.close();
    answers
}

async fn compare(steps: &[Value]) -> Vec<String> {
    let folder = std::env::temp_dir().join(format!("hub-work-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let folder: PathBuf = hub_js::path::realpath_promises(&folder).unwrap();
    let (mine, theirs) = (folder.join("aaaa"), folder.join("bbbb"));
    // Deliberate difference with 1.0.3: it converts line ends as git is configured, and then its own
    // worktree does not match the proposal. Only this side is configured to convert.
    let base = checkout(&mine, "true");
    assert_eq!(base, checkout(&theirs, "false"));
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(&placed(steps, &theirs)).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-work-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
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
        .map(|text| line(&parse(text).unwrap().to_serde(), &theirs, &base))
        .collect();
    let ours = ours(&mine, steps, &base).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        if ours != expected {
            let same = ours
                .chars()
                .zip(expected.chars())
                .take_while(|(a, b)| a == b)
                .count();
            let cut = |s: &str| {
                s.chars()
                    .skip(same.saturating_sub(300))
                    .take(600)
                    .collect::<String>()
            };
            panic!(
                "line {at}: {}\nrust      {}\nreference {}",
                steps[at],
                cut(ours),
                cut(expected)
            );
        }
    }
    assert_eq!(ours.len(), expected.len());
    ours
}

const PROJECT: &str = "11111111-1111-4111-8111-111111111111";

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn with(mut base: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

fn evidence(id: &str, remote: bool) -> Value {
    json!({ "id": id, "title": id, "text": "t", "url": "u", "at": "2026-09-01", "remote": remote })
}

const WORK: &str = "SELECT request_key,role,objective,state,scope,checkpoint,result,attempts,case_id,lease_pid,started_at IS NOT NULL AS started FROM assistant_work ORDER BY objective,role,case_id,state,attempts";
const MESSAGES: &str = "SELECT case_id,role,body,evidence FROM assistant_messages ORDER BY rowid";

fn dumps() -> [Value; 2] {
    [json!({ "dump": WORK }), json!({ "dump": MESSAGES })]
}

fn seed() -> Vec<Value> {
    let data = json!({ "folders": ["/no/existe", "$REPO", "$REPO/sub", 3] });
    vec![
        sql(format!(
            "INSERT INTO entities(id,kind,title,data) VALUES('{PROJECT}','project','Alfa','{data}')"
        )),
        sql(format!(
            "INSERT INTO assistant_profiles(project_id,config,version) VALUES('{PROJECT}','{{\"active\":true}}',1)"
        )),
    ]
}

fn enqueue(config: &Value, role: &str, key: &str, extra: Value) -> Value {
    let job = with(
        json!({ "role": role, "objective": format!("Objetivo {key}"), "key": key }),
        extra,
    );
    json!({ "enqueue": { "project": PROJECT, "config": config, "job": job } })
}

fn next(config: &Value, script: Value) -> Value {
    json!({ "next": { "project": PROJECT, "config": config }, "script": script })
}

fn case(id: &str, kind: &str, state: &str, source: Value) -> Value {
    sql(format!(
        "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,revision,updated_at,notify_after) VALUES('{id}','{PROJECT}','{kind}/{id}','{kind}','Caso {id}',5,'m','{state}','{source}','[]','fp',1,'2026-09-06T15:00:00.000Z','2026-09-06T15:00:00.000Z')"
    ))
}

fn answer(citations: Value, delegate: Value) -> Value {
    json!({ "summary": "Hecho", "criteria": ["c"], "missing": [], "citations": citations, "delegate": delegate, "extra": 1 })
}

fn role_steps() -> Vec<Value> {
    let config = json!({ "jira_owner": "yo", "jira_assignee_scope": "mine" });
    let everyone = json!({ "jira_assignee_scope": "project" });
    let ticket = |id: &str, extra: Value| {
        case(
            id,
            "jira",
            "open",
            with(
                json!({ "issue_key": "OPS-1", "url": "https://a/OPS-1", "assignee_account_id": "yo", "owned": true }),
                extra,
            ),
        )
    };
    let live = |status: &str, detail: &str| json!({ "status": status, "detail": detail, "evidence": [evidence("jira/x/OPS-1", true)] });
    let mut steps = seed();
    steps.extend([
        ticket("j1", json!({})),
        ticket("j2", json!({ "assignee_account_id": "otro", "owned": false })),
        case("s1", "slack", "open", json!({ "remote": false })),
        case("k1", "contract", "open", json!({ "contract_id": "c1", "due_at": "2026-09-10" })),
        next(&config, json!({})),
        enqueue(&config, "pm", "a", json!({})),
        enqueue(&config, "pm", "a", json!({})),
        sql("UPDATE assistant_profiles SET version=2".to_owned()),
        enqueue(&config, "pm", "gone", json!({})),
        sql("UPDATE assistant_profiles SET version=1".to_owned()),
        next(&config, json!({ "lookup": [[evidence("m1", true), evidence("m1", true)]], "model": [answer(json!(["m1"]), json!([{ "role": "secretary", "objective": "Probar" }, { "role": "developer", "objective": "Cambiar" }]))] })),
    ]);
    steps.extend(dumps());
    // The children are queued in the same instant; the order they run in is set here.
    steps.push(sql("UPDATE assistant_work SET updated_at='2000-01-01T00:00:0'||(CASE role WHEN 'secretary' THEN 1 ELSE 2 END)||'Z' WHERE state='queued'".to_owned()));
    // The children run as tasks that cannot delegate again.
    for _ in 0..2 {
        steps.push(next(
            &config,
            json!({ "model": [answer(json!([]), json!([{ "role": "secretary", "objective": "Otra" }]))] }),
        ));
    }
    steps.extend([
        enqueue(&config, "pm", "attention/jira", json!({ "caseId": "j1" })),
        next(&config, json!({ "live": [live("verified", "Leído")], "model": [answer(json!(["jira/x/OPS-1"]), json!([{ "role": "developer", "objective": "Cambiar" }]))] })),
        next(&config, json!({ "live": [live("unavailable", "Jira no respondió")] })),
        enqueue(&config, "pm", "attention/foreign", json!({ "caseId": "j2" })),
        next(&config, json!({})),
        next(&everyone, json!({ "live": [live("not_visible", "No figura")] })),
        enqueue(&config, "pm", "child/closed", json!({ "caseId": "j1" })),
        next(&config, json!({ "live": [with(live("verified", "Cerrada"), json!({ "resolved": true }))] })),
        enqueue(&config, "pm", "manual", json!({ "caseId": "j1" })),
        next(&config, json!({ "live": [live("not_visible", "No figura")] })),
        // A developer is delegated only for a ticket of the owner.
        enqueue(&everyone, "pm", "notmine", json!({ "caseId": "j2" })),
        next(&config, json!({ "live": [live("verified", "Leído")], "model": [answer(json!([]), json!([{ "role": "developer", "objective": "Cambiar" }, { "role": "secretary", "objective": "Ver" }]))] })),
        next(&config, json!({ "live": [live("verified", "Leído")], "model": [answer(json!([]), json!([]))] })),
        enqueue(&config, "secretary", "slack", json!({ "caseId": "s1" })),
        next(&config, json!({ "live": [live("verified", "Leído")], "model": [answer(json!(["jira/x/OPS-1"]), json!([]))] })),
        enqueue(&config, "secretary", "slack-empty", json!({ "caseId": "s1" })),
        next(&config, json!({ "lookup": [[evidence("m2", false)]], "model": [answer(json!(["m2"]), json!([]))] })),
        // A task without a case still asks the memory to leave the tickets to Jira.
        enqueue(&config, "pm", "ticketless", json!({})),
        next(&config, json!({ "live": [live("verified", "Leído")], "model": [answer(json!([]), json!([]))] })),
        enqueue(&config, "pm", "private-jira", json!({})),
        next(&config, json!({ "live": [with(live("verified", "Leído"), json!({ "remote": false }))], "model": [answer(json!([]), json!([]))] })),
        enqueue(&config, "pm", "unknown", json!({})),
        next(&config, json!({ "model": [answer(json!(["nada"]), json!([]))] })),
        enqueue(&config, "pm", "fails", json!({})),
        next(&config, json!({ "model": [{ "fail": "x".repeat(700) }] })),
        enqueue(&config, "pm", "aborted", json!({})),
        next(&config, json!({ "model": [{ "abort": true }] })),
        // The answer already saved is not asked again while the contracts are the same.
        next(&config, json!({ "model": [answer(json!([]), json!([]))] })),
        sql("UPDATE assistant_work SET state='queued' WHERE request_key='aborted'".to_owned()),
        next(&config, json!({})),
        sql("UPDATE assistant_work SET state='queued' WHERE request_key='aborted'".to_owned()),
        next(&config, json!({ "contracts": [[evidence("notion/c1", true)]], "activities": [[evidence("calendar/1", true)]], "model": [answer(json!(["notion/c1", "calendar/1"]), json!([]))] })),
        enqueue(&config, "pm", "attention/contract/k1/fp", json!({ "caseId": "k1" })),
        next(&config, json!({})),
        sql("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,revision,updated_at,notify_after) SELECT 'k2',project_id,'contract/k2',kind,'Caso k2',5,'m',state,source,'[]','fp',1,updated_at,notify_after FROM assistant_cases WHERE id='k1'".to_owned()),
        sql(format!("UPDATE entities SET data=json_set(data,'$.notion_contracts',json('{{\"status\":\"verified\",\"verified_at\":\"2026-09-06T14:30:00.000Z\",\"items\":[{{\"id\":\"c1\",\"end\":\"2026-09-10\"}}]}}')) WHERE id='{PROJECT}'")),
        json!({ "contracts": false }),
        next(&config, json!({})),
        json!({ "contracts": true }),
        next(&config, json!({ "contracts": [[evidence("notion/otro", true)]] })),
        enqueue(&config, "pm", "child/contract", json!({ "caseId": "k2" })),
        next(&config, json!({ "contracts": [[evidence("notion/c1", true)]], "model": [answer(json!(["notion/c1"]), json!([]))] })),
        enqueue(&config, "pm", "attention/contract/k2/old", json!({ "caseId": "k2" })),
        next(&config, json!({})),
        sql("INSERT INTO assistant_work(id,project_id,request_key,role,objective,state,scope,updated_at,lease_pid) SELECT 'dead',project_id,'dead',role,objective,'running',scope,updated_at,999999999 FROM assistant_work LIMIT 1".to_owned()),
        sql("INSERT INTO assistant_work(id,project_id,request_key,role,objective,state,scope,updated_at,lease_pid) SELECT 'alive',project_id,'alive',role,objective,'running',scope,updated_at,1 FROM assistant_work LIMIT 1".to_owned()),
        json!({ "recover": true }),
    ]);
    steps.extend(dumps());
    for (n, tokens) in [10, 40, 20, 90, 30, 50, 70, 60, 80, 100, 110, 5]
        .iter()
        .enumerate()
    {
        steps.push(sql(format!("INSERT INTO assistant_usage(project_id,role,model,input,output,at,local_day,measured) VALUES('{PROJECT}','pm','a',{tokens},1,'x','x',1)")));
        if n < 2 {
            steps.push(sql(format!("INSERT INTO assistant_usage(project_id,role,model,input,output,at,local_day,measured) VALUES('{PROJECT}','qa','b',{tokens},0,'x','x',1)")));
        }
    }
    for (n, tokens) in [7000, 9000, 8000].iter().enumerate() {
        steps.push(sql(format!("INSERT INTO assistant_usage(project_id,role,model,input,output,at,local_day,measured) VALUES('{PROJECT}','dev','c',{tokens},0,'x','x',1)")));
        steps.push(sql(format!("INSERT INTO assistant_usage(project_id,role,model,input,output,at,local_day,measured) VALUES('{PROJECT}','dev','c',{n},999999,'x','x',0)")));
    }
    steps.push(json!({ "estimates": PROJECT }));
    // A case of another project does not come with a task of this one.
    steps.push(sql("INSERT INTO entities(id,kind,title,data) VALUES('99999999-1111-4111-8111-111111111111','project','Ajeno','{}')".to_owned()));
    steps.push(sql("INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,revision,updated_at,notify_after) VALUES('ajeno','99999999-1111-4111-8111-111111111111','slack/ajeno','slack','Caso ajeno',5,'m','open','{}','[]','fp',1,'2026-09-06T15:00:00.000Z','2026-09-06T15:00:00.000Z')".to_owned()));
    steps.push(sql(
        "UPDATE assistant_work SET state='cancelled' WHERE state IN ('queued','running')"
            .to_owned(),
    ));
    steps.push(enqueue(
        &config,
        "pm",
        "foreign",
        json!({ "caseId": "ajeno" }),
    ));
    steps.push(next(
        &config,
        json!({ "model": [answer(json!([]), json!([]))] }),
    ));
    // What the model answers, or how it fails, does not reach a task cancelled meanwhile.
    let cancel = "UPDATE assistant_work SET state='cancelled' WHERE state='running'";
    for (key, role, late) in [
        ("late-pm", "pm", json!({ "meanwhile": cancel })),
        (
            "late-secretary",
            "secretary",
            json!({ "meanwhile": cancel }),
        ),
        (
            "late-failure",
            "qa",
            json!({ "meanwhile": cancel, "then": "tarde" }),
        ),
    ] {
        steps.push(enqueue(&config, role, key, json!({})));
        let answered = with(answer(json!([]), json!([])), late);
        steps.push(next(&config, json!({ "model": [answered] })));
    }
    steps.extend(dumps());
    steps
}

fn proposal(changes: Value) -> Value {
    json!({ "ready": true, "criteria": ["compila"], "summary": "Cambio", "changes": changes })
}

fn change(path: &str, before: &str, after: &str) -> Value {
    json!({ "path": path, "before": before, "after": after })
}

fn developer_steps() -> Vec<Value> {
    let config = |files: Value, verify: Value| json!({ "repository": "$REPO", "files": files, "verify": verify });
    let files = json!(["sub/other.txt", "file.txt", "file.txt"]);
    // Windows has no sandbox for a command of the project: there only `git diff --check` verifies.
    let check = if cfg!(windows) {
        json!([])
    } else {
        json!(["grep", "-q", "cuatro", "file.txt"])
    };
    let good = config(files.clone(), check);
    let edit = json!([
        change("file.txt", "uno\n", "cuatro\n"),
        change("file.txt", "cuatro\n", "cuatro $&\n"),
        change("sub/other.txt", "tres", "cinco")
    ]);
    let mut steps = seed();
    steps.extend([
        enqueue(&good, "developer", "ok", json!({})),
        next(
            &good,
            json!({ "lookup": [[evidence("m1", false)]], "model": [proposal(edit.clone())] }),
        ),
    ]);
    steps.extend(dumps());
    // A restart finds its commit and does not repeat it.
    steps.push(sql("UPDATE assistant_work SET state='queued',checkpoint=json_remove(checkpoint,'$.sha','$.verified') WHERE request_key='ok'".to_owned()));
    steps.push(next(&good, json!({})));
    steps.push(sql(
        "UPDATE assistant_work SET state='queued' WHERE request_key='ok'".to_owned(),
    ));
    steps.push(next(&good, json!({})));
    steps.push(sql("UPDATE assistant_work SET state='queued',checkpoint=json_set(checkpoint,'$.sha','0000000000000000000000000000000000000000') WHERE request_key='ok'".to_owned()));
    steps.push(next(&good, json!({})));
    steps.extend(dumps());
    let outcomes: Vec<(&str, Value, Value)> = vec![
        (
            "notready",
            good.clone(),
            json!({ "ready": false, "criteria": [], "summary": "Faltan datos", "changes": [] }),
        ),
        (
            "twice",
            good.clone(),
            proposal(json!([change("file.txt", "dos\n", "x")])),
        ),
        (
            "outside",
            good.clone(),
            proposal(json!([change("big.txt", "x", "y")])),
        ),
        (
            "same",
            good.clone(),
            proposal(json!([change("file.txt", "uno", "uno")])),
        ),
        (
            "whitespace",
            good.clone(),
            proposal(json!([change("file.txt", "uno\n", "uno  \n")])),
        ),
        (
            "unverified",
            config(files.clone(), json!(["grep", "-q", "nada", "file.txt"])),
            proposal(edit.clone()),
        ),
        (
            "noverify",
            config(files.clone(), json!([])),
            proposal(edit.clone()),
        ),
        (
            "writes",
            config(files.clone(), json!(["sh", "-c", "echo x > file.txt"])),
            proposal(edit.clone()),
        ),
        (
            "escapes",
            config(
                files.clone(),
                json!(["sh", "-c", "echo x > $SHELL/outside || exit 7"]),
            ),
            proposal(edit.clone()),
        ),
        (
            "temp",
            config(
                files.clone(),
                json!([
                    "sh",
                    "-c",
                    "echo x > $TMPDIR/a && test $CI = 1 && test $HOME = $TMPDIR"
                ]),
            ),
            proposal(edit.clone()),
        ),
        (
            "missing",
            config(files.clone(), json!(["no-existe-esto"])),
            proposal(edit.clone()),
        ),
        (
            "big",
            config(json!(["big.txt"]), json!([])),
            proposal(json!([])),
        ),
        (
            "link",
            config(json!(["link.txt"]), json!([])),
            proposal(json!([])),
        ),
        (
            "absent",
            config(json!(["no.txt"]), json!([])),
            proposal(json!([])),
        ),
        (
            "directory",
            config(json!(["sub"]), json!([])),
            proposal(json!([])),
        ),
        (
            "sibling",
            config(
                files.clone(),
                json!(["sh", "-c", "echo x > ../outside || exit 8"]),
            ),
            proposal(edit.clone()),
        ),
    ];
    for (key, config, proposed) in outcomes {
        steps.push(enqueue(&config, "developer", key, json!({})));
        steps.push(next(&config, json!({ "model": [proposed] })));
    }
    steps.extend(dumps());
    // A proposal that arrives for a task cancelled meanwhile is neither saved nor committed.
    let late =
        json!({ "meanwhile": "UPDATE assistant_work SET state='cancelled' WHERE state='running'" });
    steps.push(enqueue(&good, "developer", "late", json!({})));
    steps.push(next(
        &good,
        json!({ "model": [with(proposal(edit.clone()), late)] }),
    ));
    steps.extend(dumps());
    // The scope is checked before queueing and again before running.
    for (key, config) in [
        (
            "relative",
            json!({ "repository": "repo", "files": ["file.txt"] }),
        ),
        (
            "unregistered",
            json!({ "repository": "$SIDE", "files": ["file.txt"] }),
        ),
        (
            "nowhere",
            json!({ "repository": "$SIDE/nada", "files": ["file.txt"] }),
        ),
        (
            "subfolder",
            json!({ "repository": "$REPO/sub", "files": ["other.txt"] }),
        ),
        ("hidden", config(json!([".env"]), json!([]))),
        ("parent", config(json!(["sub/../file.txt"]), json!([]))),
        ("absolute", config(json!(["/etc/hosts"]), json!([]))),
        ("modules", config(json!(["node_modules/a"]), json!([]))),
        ("colon", config(json!(["a:b"]), json!([]))),
        ("nofiles", config(json!([]), json!([]))),
    ] {
        steps.push(enqueue(&config, "developer", key, json!({})));
    }
    // A key already queued is answered without looking at the scope again.
    steps.push(enqueue(
        &json!({ "repository": "repo", "files": ["file.txt"] }),
        "developer",
        "ok",
        json!({}),
    ));
    steps.push(next(
        &config(json!([]), json!([])),
        json!({ "model": [answer(json!([]), json!([]))] }),
    ));
    steps.push(enqueue(&good, "developer", "moved", json!({})));
    steps.push(next(&config(files, json!(["true"])), json!({})));
    steps.extend(dumps());
    steps
}

#[tokio::test(flavor = "multi_thread")]
async fn the_queue_and_its_roles_match() {
    compare(&role_steps()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn development_and_its_verification_match() {
    let lines = compare(&developer_steps()).await;
    assert!(lines.iter().any(|l| l.contains("\"verified\":true")));
}
