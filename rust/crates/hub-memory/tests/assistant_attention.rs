//! The attention of the assistants against 1.0.3: what is asked of the model and the sources, what
//! is kept of each case and what is sent. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use common::{context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::assistants::PROFILE;
use hub_contracts::modules::ModuleId;
use hub_js::{JsValue, parse, parse_date, stringify};
use hub_memory::assistants::attention::{Attention, Desk, Exclude, Observation, accepts};
use hub_memory::assistants::jira::{LiveEvidence, Status};
use hub_memory::assistants::model::{AgentModel, Expected, Turn};
use hub_memory::assistants::signal::{Kind, Signal};
use hub_memory::assistants::slack::{Channel, SlackRead};
use hub_memory::data::Data;
use hub_memory::sql::{jsons, write};
use hub_memory::store::Store;
use hub_memory::{Cancel, CancelHandle, Clock, Error, Reply};
use hub_store::Database;
use serde_json::{Value, json};

#[derive(Default)]
struct World {
    now: AtomicI64,
    external: AtomicBool,
    jira_off: AtomicBool,
    stale: AtomicBool,
    script: Mutex<HashMap<String, VecDeque<Value>>>,
    calls: Mutex<Vec<Value>>,
    stop: Mutex<Option<CancelHandle>>,
    db: OnceLock<Database>,
}

impl World {
    fn call(&self, name: &str, value: Value) {
        self.calls.lock().unwrap().push(json!([name, value]));
    }

    /// Runs the statements the script leaves for the moment after `name` is asked.
    async fn after(&self, name: &str) -> Result<(), Error> {
        let queries: Vec<Value> = self
            .script
            .lock()
            .unwrap()
            .remove(&format!("after_{name}"))
            .map(Into::into)
            .unwrap_or_default();
        for query in queries {
            let query = query.as_str().unwrap().to_owned();
            let db = self.db.get().unwrap();
            write(db, move |sql| Ok(sql.query(&query, &[]).map(drop)?)).await?;
        }
        Ok(())
    }

    fn next(&self, name: &str, fallback: Value) -> Result<Value, Error> {
        let stopped = self
            .script
            .lock()
            .unwrap()
            .get("stop")
            .is_some_and(|names| names.iter().any(|n| n == name));
        if stopped && let Some(handle) = self.stop.lock().unwrap().as_ref() {
            handle.cancel();
        }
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
}

fn values(value: &Value) -> Vec<JsValue> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(JsValue::from)
        .collect()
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
                    "remoteAllowed": turn.remote_allowed, "owner": turn.owner,
                    "team": turn.team,
                }),
            );
            self.after("model").await?;
            let answer = self.next("model", json!({ "fail": "sin respuesta" }))?;
            Ok(JsValue::from(&answer))
        })
    }

    fn external(&self) -> Reply<'_, bool, Error> {
        Box::pin(async { Ok(self.external.load(Ordering::SeqCst)) })
    }
}

struct Room(Arc<World>);

impl Channel for Room {
    fn roots(&mut self, _: i64) -> Reply<'_, Vec<String>, Error> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn thread<'a>(&'a mut self, ts: &'a str, refresh: bool) -> Reply<'a, SlackRead, Error> {
        Box::pin(async move {
            self.0
                .call("thread", json!({ "ts": ts, "refresh": refresh }));
            let empty = json!({ "messages": [], "fingerprint": "none", "handled": false });
            Ok(read_of(&self.0.next("thread", empty)?))
        })
    }

    fn send<'a>(&'a mut self, ts: &'a str, text: &'a str, _: &'a str) -> Reply<'a, String, Error> {
        Box::pin(async move {
            self.0.call("send", json!({ "ts": ts, "text": text }));
            self.0.after("send").await?;
            let next = self
                .0
                .script
                .lock()
                .unwrap()
                .get_mut("send")
                .and_then(VecDeque::pop_front);
            let answer = next.unwrap_or_else(|| json!("1.1"));
            if let Some(message) = answer["rejected"].as_str() {
                return Err(ContractError::coded(429, message.to_owned(), "slack_rejected").into());
            }
            if let Some(message) = answer["fail"].as_str() {
                return Err(ContractError::new(500, message.to_owned()).into());
            }
            Ok(answer.as_str().unwrap().to_owned())
        })
    }
}

struct Sources(Arc<World>);

impl Desk for Sources {
    fn lookup<'a>(
        &'a self,
        project: &'a str,
        query: &'a str,
        exclude: Exclude,
    ) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async move {
            let mut asked = json!({ "jira": exclude.jira });
            for (name, value) in [
                ("channel", exclude.channel),
                ("root", exclude.root),
                ("key", exclude.key),
            ] {
                if let Some(value) = value {
                    asked[name] = json!(value);
                }
            }
            self.0.call(
                "lookup",
                json!({ "project": project, "query": query, "exclude": asked }),
            );
            Ok(values(&self.0.next("lookup", json!([]))?))
        })
    }

    fn channel<'a>(
        &'a self,
        project: &'a str,
        watch: &'a Value,
        _: &'a Cancel,
    ) -> Reply<'a, Box<dyn Channel>, Error> {
        Box::pin(async move {
            self.0.call(
                "channel",
                json!({ "project": project, "channel": watch["channel"] }),
            );
            Ok(Box::new(Room(self.0.clone())) as Box<dyn Channel>)
        })
    }

    fn current<'a>(&'a self, _: &'a str, _: f64) -> Reply<'a, bool, Error> {
        Box::pin(async { Ok(!self.0.stale.load(Ordering::SeqCst)) })
    }

    fn live_evidence<'a>(
        &'a self,
        project: &'a str,
        case: &'a JsValue,
        question: &'a str,
        _: &'a Cancel,
    ) -> Reply<'a, LiveEvidence, Error> {
        Box::pin(async move {
            let part = |name: &str| case.get(name).map(JsValue::to_serde).unwrap_or(Value::Null);
            self.0.call("live", json!({ "project": project, "kind": part("kind"), "key": part("source_key"), "question": question }));
            let none = json!({ "status": "not_applicable", "detail": "", "evidence": [] });
            let live = self.0.next("live", none)?;
            Ok(LiveEvidence {
                status: match live["status"].as_str().unwrap() {
                    "verified" => Status::Verified,
                    "not_visible" => Status::NotVisible,
                    "unavailable" => Status::Unavailable,
                    _ => Status::NotApplicable,
                },
                detail: live["detail"].as_str().unwrap().to_owned(),
                evidence: values(&live["evidence"]),
                remote: live["remote"].as_bool(),
                resolved: live["resolved"].as_bool(),
            })
        })
    }

    fn contracts_enabled(&self) -> bool {
        true
    }

    fn activities<'a>(&'a self, _: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn jira_enabled(&self) -> bool {
        !self.0.jira_off.load(Ordering::SeqCst)
    }

    fn contract_evidence<'a>(&'a self, _: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(async move { Ok(values(&self.0.next("contracts", json!([]))?)) })
    }
}

fn signal_of(value: &Value) -> Signal {
    let text = |name: &str| value[name].as_str().unwrap_or_default().to_owned();
    Signal {
        key: text("key"),
        kind: match value["kind"].as_str().unwrap() {
            "jira" => Kind::Jira,
            "meeting" => Kind::Meeting,
            "pr" => Kind::Pr,
            "slack" => Kind::Slack,
            _ => Kind::Contract,
        },
        title: text("title"),
        text: text("text"),
        at: text("at"),
        url: text("url"),
        score: value["score"].as_f64().unwrap(),
        reasons: value["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_owned())
            .collect(),
        fingerprint: text("fingerprint"),
        source: Data::new(Some(&JsValue::from(&value["source"]))),
        evidence: value["evidence"]
            .as_array()
            .map(|items| items.iter().map(JsValue::from).collect()),
    }
}

fn read_of(value: &Value) -> SlackRead {
    SlackRead {
        messages: values(&value["messages"]),
        fingerprint: value["fingerprint"].as_str().unwrap().to_owned(),
        handled: value["handled"] == true,
        signal: value.get("signal").filter(|s| !s.is_null()).map(signal_of),
    }
}

async fn run(
    store: &Store,
    world: &Arc<World>,
    attention: &Attention,
    step: &Value,
) -> Result<JsValue, Error> {
    let db = &store.context.db;
    let said = |value: Value| JsValue::from(&value);
    let (handle, cancel) = Cancel::pair();
    *world.stop.lock().unwrap() = Some(handle);
    if let Some(time) = step["clock"].as_str() {
        world.now.store(parse_date(time).unwrap(), Ordering::SeqCst);
    } else if let Some(query) = step["sql"].as_str() {
        let query = query.to_owned();
        write(db, move |sql| Ok(sql.query(&query, &[]).map(drop)?)).await?;
    } else if let Some(query) = step["dump"].as_str() {
        let query = query.to_owned();
        return write(db, move |sql| jsons(&sql.query(&query, &[])?)).await;
    } else if let Some(set) = step.get("set") {
        for (name, flag, invert) in [
            ("external", &world.external, false),
            ("jira", &world.jira_off, true),
            ("current", &world.stale, true),
        ] {
            if let Some(value) = set[name].as_bool() {
                flag.store(value != invert, Ordering::SeqCst);
            }
        }
    } else if let Some(asked) = step.get("observe") {
        let config = PROFILE.parse(Some(&asked["config"]))?;
        let signal = signal_of(&asked["signal"]);
        let thread = asked.get("thread").map(read_of);
        let observation = Observation {
            project: asked["project"].as_str().unwrap(),
            profile: &config,
            version: 1.0,
            signal: &signal,
            thread: thread.as_ref(),
            instruction: asked["instruction"].as_str(),
            defer: asked["defer"] == true,
            expected: asked["expected"].as_f64(),
        };
        let row = attention.observe(observation, &cancel).await?;
        return Ok(row.unwrap_or(JsValue::Null));
    } else if let Some(id) = step["get"].as_str() {
        return attention.get(id).await;
    } else if let Some(ids) = step["dismiss"].as_array() {
        let ids = ids.iter().map(|i| i.as_str().unwrap().to_owned()).collect();
        return Ok(said(json!(attention.dismiss(ids).await?)));
    } else if let Some(ids) = step["restore"].as_array() {
        let ids = ids.iter().map(|i| i.as_str().unwrap().to_owned()).collect();
        return Ok(said(json!(attention.restore(ids).await?)));
    } else if step["recover"] == true {
        attention.recover().await?;
    } else if let Some(message) = step["accepts"].as_str() {
        return Ok(JsValue::Bool(accepts(message)));
    } else {
        let asked = &step["approve"];
        let config = PROFILE.parse(Some(&asked["config"]))?;
        let id = asked["id"].as_str().unwrap();
        let revision = asked["revision"].as_f64().unwrap();
        return attention.approve(id, revision, &config, 1.0, &cancel).await;
    }
    Ok(JsValue::Null)
}

/// The keys of every object in order, and the identifiers each side draws at random blanked.
fn level(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(level).collect(),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            // `now()` of the memory is the clock of each process.
            let entry = |key: &String| {
                let drawn = (key == "updated_at" && map[key] != NOW)
                    || (key == "sender_pid"
                        && map[key]
                            .as_f64()
                            .is_some_and(|pid| pid > 1.0 && pid != 999999999.0));
                let value = if drawn { json!("*") } else { level(&map[key]) };
                (key.clone(), value)
            };
            Value::Object(keys.into_iter().map(entry).collect())
        }
        Value::String(text)
            if text.len() == 36
                && uuid::Uuid::parse_str(text).is_ok()
                && !text.contains("-1111-4111-8111-") =>
        {
            json!("*")
        }
        value => value.clone(),
    }
}

fn line(value: &Value) -> String {
    stringify(&JsValue::from(&level(value)))
}

async fn ours(memory: &Path, steps: &[Value]) -> Vec<String> {
    let world = Arc::new(World::default());
    let mut context = context(memory, world.clone(), world.clone());
    context.clock = world.clone();
    let db = context.db.clone();
    world.db.set(db.clone()).ok().unwrap();
    let store = Store::new(context);
    let attention = Attention::new(
        store.clone(),
        world.clone(),
        Arc::new(Sources(world.clone())),
    );
    let mut answers = Vec::new();
    for step in steps {
        *world.script.lock().unwrap() = step["script"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, queue)| (name.clone(), queue.as_array().unwrap().clone().into()))
            .collect();
        world.calls.lock().unwrap().clear();
        let answer = match run(&store, &world, &attention, step).await {
            Ok(value) => value.to_serde(),
            Err(Error::Refused(error)) => json!({ "error": error.message }),
            Err(error) => panic!("{error}"),
        };
        let calls = Value::Array(world.calls.lock().unwrap().clone());
        answers.push(line(&json!({ "answer": answer, "calls": calls })));
    }
    db.close();
    answers
}

async fn compare(steps: &[Value]) -> Vec<String> {
    let folder = std::env::temp_dir().join(format!("hub-attention-{}", uuid::Uuid::new_v4()));
    let (mine, theirs) = (folder.join("rust"), folder.join("reference"));
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let file = folder.join("steps.json");
    std::fs::write(&file, serde_json::to_vec(steps).unwrap()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("assistant-attention-reference.mjs"))
        .arg(&theirs)
        .arg(&file)
        .env("REPOSITORY", repository())
        .env("TZ", "America/Argentina/Buenos_Aires")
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
        .map(|text| line(&parse(text).unwrap().to_serde()))
        .collect();
    let ours = ours(&mine, steps).await;
    std::fs::remove_dir_all(&folder).unwrap();
    for (at, (ours, expected)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(ours, expected, "line {at}: {}", steps[at]);
    }
    assert_eq!(ours.len(), expected.len());
    ours
}

const PROJECT: &str = "11111111-1111-4111-8111-111111111111";
const CONNECTOR: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const NOW: &str = "2026-09-06T15:00:00.000Z";

fn sql(query: String) -> Value {
    json!({ "sql": query })
}

fn config() -> Value {
    json!({ "delay_minutes": 10, "style": "breve", "slack": [{ "connector_id": CONNECTOR, "channel": "C11", "owner": "U11", "team": "T11", "colleagues": [] }] })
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

/// A thread signal; `root` names the thread.
fn slack(root: &str, text: &str, fingerprint: &str, extra: Value) -> Value {
    let source = json!({ "connector_id": CONNECTOR, "channel": "C11", "team": "T11", "owner": "U11", "root": root, "ts": "100.5", "mention": false, "question": true });
    with(
        json!({ "key": format!("slack/T11/C11/{root}"), "kind": "slack", "title": "Hilo", "text": text, "at": "2026-09-06T14:00:00.000Z", "url": "u", "score": 5, "reasons": ["Pregunta", "Sin respuesta"], "fingerprint": fingerprint, "source": source }),
        extra,
    )
}

fn source(signal: &Value, extra: Value) -> Value {
    with(signal["source"].clone(), extra)
}

fn thread(fingerprint: &str, signal: &Value, messages: Value) -> Value {
    json!({ "messages": messages, "fingerprint": fingerprint, "handled": false, "signal": signal })
}

fn answer(status: &str, draft: &str, citations: Value, urgency: u32) -> Value {
    json!({ "relevant": true, "status": status, "explanation": "Porque sí", "draft": draft, "citations": citations, "urgency": urgency })
}

fn live(status: &str, detail: &str, evidence: Value) -> Value {
    json!({ "status": status, "detail": detail, "evidence": evidence })
}

fn observe(signal: &Value, extra: Value, script: Value) -> Value {
    let observe = with(
        json!({ "project": PROJECT, "config": config(), "signal": signal }),
        extra,
    );
    json!({ "observe": observe, "script": script })
}

const CASES: &str = "SELECT source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,revision,notify_after,notified_revision,send_id IS NOT NULL AS sending,receipt,sender_pid IS NOT NULL AS owned FROM assistant_cases ORDER BY source_key";
const MESSAGES: &str = "SELECT role,body,evidence FROM assistant_messages ORDER BY rowid";
const WORK: &str = "SELECT id,state,scope,lease_pid FROM assistant_work ORDER BY id";

fn dumps() -> [Value; 2] {
    [json!({ "dump": CASES }), json!({ "dump": MESSAGES })]
}

fn seed() -> Vec<Value> {
    vec![
        json!({ "clock": NOW }),
        sql(format!(
            "INSERT INTO entities(id,kind,title,data) VALUES('{PROJECT}','project','Alfa','{{}}')"
        )),
        sql(format!(
            "INSERT INTO assistant_profiles(project_id,config,version) VALUES('{PROJECT}','{{\"active\":true}}',1)"
        )),
        sql(format!(
            "INSERT INTO connectors(id,provider,name,config,project_ids,enabled) VALUES('{CONNECTOR}','slack','s','{{}}','[\"{PROJECT}\"]',1)"
        )),
    ]
}

/// Seven messages of the owner in the channel.
fn examples() -> Vec<Value> {
    let entity = "99999999-1111-4111-8111-111111111111";
    let mut steps = vec![
        sql(format!("INSERT INTO entities(id,kind,title,data) VALUES('{entity}','message','m','{{\"channel\":\"C11\"}}')")),
        sql(format!("INSERT INTO sources(id,entity_id,provider,account,external_id,connector_id,status) VALUES('s1','{entity}','slack','a','x','{CONNECTOR}','active')")),
        sql("INSERT INTO versions(id,source_id,content_hash,original_path) VALUES('v1','s1','h','p')".to_owned()),
        sql("UPDATE sources SET current_version_id='v1' WHERE id='s1'".to_owned()),
    ];
    for n in 0..7 {
        steps.push(sql(format!("INSERT INTO fragments(id,version_id,ordinal,text,start_time,metadata) VALUES('f{n}','v1',{n},'ejemplo {n}','2026-09-0{}T00:00:00.000Z','{{\"speaker_label\":\"U11\"}}')", n + 1)));
        steps.push(sql(format!(
            "INSERT INTO fragment_projects(fragment_id,project_id) VALUES('f{n}','{PROJECT}')"
        )));
    }
    steps
}

fn observe_steps() -> Vec<Value> {
    let mut steps = seed();
    let ask = "¿En qué quedó el ticket OPS-1, sigue abierto?";
    let a = slack("1.0", ask, "f1", json!({}));
    let long = "x".repeat(700);
    let mut said = vec![
        json!({ "ts": "100.5", "user": "U2", "text": ask }),
        json!({ "ts": "101", "user": "U3", "text": "corto" }),
        json!({ "ts": "102", "text": "sin autor" }),
        json!({ "ts": "103", "user": "U4" }),
    ];
    said.extend(
        (4..11).map(
            |n| json!({ "ts": format!("10{n}"), "user": "U5", "text": format!("mensaje {n}") }),
        ),
    );
    said[8]["text"] = json!(long);
    let messages = Value::Array(said);
    let jira = live("verified", "Leído", json!([evidence("jira/x/OPS-1", true)]));
    let talk = json!({ "thread": thread("f1", &a, messages) });
    steps.extend(examples());
    // Too recent and unknown: nothing is recorded.
    let recent = slack("9.0", ask, "f", json!({ "at": "2026-09-06T14:55:00.000Z" }));
    steps.push(observe(&recent, json!({}), json!({})));
    steps.push(observe(&a, talk.clone(), json!({ "live": [jira], "model": [answer("supported", " Sigue abierto ", json!(["jira/x/OPS-1"]), 7)] })));
    steps.extend(dumps());
    steps.push(observe(&a, talk.clone(), json!({ "live": [jira] })));
    steps.push(observe(&a, talk.clone(), json!({ "live": [live("verified", "Cambió", json!([evidence("jira/x/OPS-1", true)]))], "model": [answer("supported", "Cerrado", json!(["otra"]), 3)], "lookup": [[evidence("m1", true)]] })));
    steps.extend(dumps());
    // A state question that Jira cannot verify.
    let b = slack("2.0", ask, "f2", json!({}));
    steps.push(observe(&b, json!({}), json!({ "live": [live("unavailable", "Jira no respondió", json!([]))], "lookup": [[evidence("m1", true)]], "model": [answer("supported", "Sigue", json!(["m1"]), 2)] })));
    // Cites memory but not the ticket.
    let c = slack("3.0", ask, "f3", json!({}));
    steps.push(observe(&c, json!({}), json!({ "live": [jira], "contracts": [[evidence("notion/1", true)]], "model": [answer("supported", "Sigue", json!(["notion/1"]), 9)] })));
    // Nothing supported the first time: the memory is read and the model asked again.
    let d = slack("4.0", "Necesito la demo", "f4", json!({}));
    steps.push(observe(&d, json!({}), json!({ "lookup": [[evidence("m2", true), evidence("a0", false)]], "model": [answer("supported", "Va", json!(["m2"]), 1)] })));
    let e = slack("5.0", "Necesito la demo", "f5", json!({}));
    steps.push(observe(&e, json!({}), json!({ "live": [jira], "model": [answer("missing", "", json!([]), 1), answer("supported", "Ahora sí", json!(["m3"]), 4)], "lookup": [[evidence("m3", true)]] })));
    // A greeting needs no source; supported without draft says so.
    let thanks = slack("6.0", "<@U11> gracias!", "f6", json!({}));
    steps.push(observe(
        &thanks,
        json!({}),
        json!({ "live": [jira], "model": [answer("supported", "  ", json!([]), 1)] }),
    ));
    // Neither asked nor backed by anything.
    let mut idle = slack("7.0", "nota suelta", "f7", json!({}));
    idle["source"] = source(&idle, json!({ "question": false }));
    steps.push(observe(&idle, json!({}), json!({})));
    let mut irrelevant = slack("8.0", "Nota al pasar", "f8", json!({}));
    irrelevant["source"] = source(&irrelevant, json!({ "question": false }));
    let mut not_mine = answer("supported", "x", json!(["m4"]), 1);
    not_mine["relevant"] = json!(false);
    steps.push(observe(
        &irrelevant,
        json!({}),
        json!({ "lookup": [[evidence("m4", true)]], "model": [not_mine.clone()] }),
    ));
    // The model fails: kept to retry, after an hour.
    let f = slack(
        "10.0",
        "Urgente: confirmá la demo",
        "f10",
        json!({ "score": 6 }),
    );
    steps.push(observe(
        &f,
        json!({}),
        json!({ "model": [{ "fail": "Sin créditos" }] }),
    ));
    steps.push(observe(
        &f,
        json!({}),
        json!({ "model": [{ "fail": "no debería" }] }),
    ));
    steps.push(sql(format!(
        "UPDATE assistant_cases SET updated_at='{NOW}' WHERE source_key='slack/T11/C11/10.0'"
    )));
    steps.push(json!({ "clock": "2026-09-06T16:00:00.000Z" }));
    steps.push(observe(&f, json!({}), json!({ "lookup": [[evidence("m5", true)]], "model": [answer("supported", "Listo", json!(["m5"]), 2)] })));
    steps.push(json!({ "clock": NOW }));
    // The retry waits an hour from the last write.
    let r = slack("16.0", "¿Revisás la demo?", "f16", json!({}));
    steps.push(observe(
        &r,
        json!({}),
        json!({ "model": [{ "fail": "Sin créditos" }] }),
    ));
    steps.push(sql("UPDATE assistant_cases SET updated_at='2026-09-06T14:30:00.000Z' WHERE source_key='slack/T11/C11/16.0'".to_owned()));
    steps.push(observe(
        &r,
        json!({}),
        json!({ "model": [{ "fail": "otra vez" }] }),
    ));
    // A supported answer without citations to something that asks for them.
    let s = slack("17.0", "¿Sale la demo?", "f17", json!({}));
    steps.push(observe(&s, json!({}), json!({ "lookup": [[evidence("m1", true)]], "model": [answer("supported", "Sale", json!([]), 2)] })));
    let t = slack("18.0", ask, "f18", json!({}));
    steps.push(observe(&t, json!({}), json!({ "live": [live("not_visible", "No figura", json!([evidence("jira/x/OPS-1", true)]))], "model": [answer("supported", "Sigue", json!(["jira/x/OPS-1"]), 2)] })));
    // Deferred, then judged; then an instruction of the owner against a revision.
    let g = slack("11.0", "¿Confirmás la reunión?", "f11", json!({}));
    steps.push(observe(
        &g,
        json!({ "defer": true }),
        json!({ "lookup": [[evidence("m6", true)]] }),
    ));
    steps.push(observe(
        &g,
        json!({ "defer": true }),
        json!({ "lookup": [[evidence("m6", true)]] }),
    ));
    steps.push(observe(&g, json!({}), json!({ "lookup": [[evidence("m6", true)]], "model": [answer("supported", "Sí", json!(["m6"]), 2)] })));
    steps.push(observe(
        &g,
        json!({ "instruction": "más corto", "expected": 1 }),
        json!({}),
    ));
    steps.push(observe(&g, json!({ "instruction": "más corto", "expected": 2 }), json!({ "lookup": [[evidence("m6", true)]], "model": [answer("conflicting", "No", json!(["m6"]), 2)] })));
    steps.push(observe(
        &g,
        json!({ "instruction": "" }),
        json!({ "lookup": [[evidence("m6", true)]] }),
    ));
    steps.extend(dumps());
    // What may not leave this machine.
    steps.push(json!({ "set": { "external": true } }));
    let h = slack("12.0", "¿Revisás OPS-2?", "f12", json!({}));
    let mut private = live(
        "verified",
        "Leído",
        json!([
            evidence("jira/x/OPS-2", false),
            evidence("jira/x/OPS-3", true)
        ]),
    );
    private["remote"] = json!(false);
    steps.push(observe(&h, json!({}), json!({ "live": [private], "contracts": [[evidence("notion/2", false)]], "model": [answer("supported", "Ok", json!(["jira/x/OPS-3"]), 2)] })));
    steps.push(sql(format!(
        "UPDATE connectors SET config='{{\"remote_processing\":false}}' WHERE id='{CONNECTOR}'"
    )));
    let i = slack("13.0", "¿Revisás la demo?", "f13", json!({}));
    steps.push(observe(&i, json!({}), json!({ "lookup": [[evidence("m7", true), evidence("m8", false)]], "model": [answer("supported", "Ok", json!(["m7"]), 2)] })));
    steps.push(sql(format!(
        "UPDATE connectors SET config='{{}}' WHERE id='{CONNECTOR}'"
    )));
    steps.push(json!({ "set": { "external": false } }));
    // Sources that are not a thread are recorded without the model.
    let ticket = json!({ "key": "jira/OPS-9", "kind": "jira", "title": "OPS-9", "text": "Tarea", "at": "2026-09-05", "url": "u", "score": 6, "reasons": ["Vence"], "fingerprint": "j1", "source": { "issue_key": "OPS-9" }, "evidence": [evidence("jira/x/OPS-9", true)] });
    let pr = json!({ "key": "pr/1", "kind": "pr", "title": "PR", "text": "Revisar", "at": "2026-09-05", "url": "u", "score": 4, "reasons": ["Te pidieron revisión"], "fingerprint": "p1", "source": {} });
    for _ in 0..2 {
        steps.push(observe(&ticket, json!({}), json!({})));
        steps.push(observe(
            &pr,
            json!({}),
            json!({ "lookup": [[evidence("m9", false)]] }),
        ));
    }
    let mut moved = ticket.clone();
    moved["evidence"] = json!([evidence("jira/x/OPS-9b", true)]);
    steps.push(observe(&moved, json!({}), json!({})));
    steps.push(sql("UPDATE assistant_cases SET source=json_set(source,'$.refresh',1) WHERE source_key='jira/OPS-9'".to_owned()));
    steps.push(observe(&moved, json!({}), json!({})));
    steps.push(sql("UPDATE assistant_cases SET source=json_set(source,'$.jira_verification','out_of_scope'),state='closed' WHERE source_key='jira/OPS-9'".to_owned()));
    steps.push(observe(&ticket, json!({}), json!({})));
    steps.push(sql(
        "UPDATE assistant_cases SET state='handled' WHERE source_key='pr/1'".to_owned(),
    ));
    steps.push(observe(&pr, json!({}), json!({})));
    steps.push(sql(
        "UPDATE assistant_cases SET state='sent' WHERE source_key='slack/T11/C11/1.0'".to_owned(),
    ));
    steps.push(observe(&a, json!({}), json!({})));
    let mut same_time = slack("1.0", ask, "f19", json!({}));
    same_time["source"] = source(&same_time, json!({ "ts": "100.5" }));
    steps.push(observe(&same_time, json!({}), json!({ "live": [jira], "model": [answer("supported", "No va", json!(["jira/x/OPS-1"]), 2)] })));
    let mut later = slack("1.0", ask, "f20", json!({}));
    later["source"] = source(&later, json!({ "ts": "200" }));
    steps.push(observe(&later, json!({}), json!({ "live": [jira], "model": [answer("supported", "Nuevo", json!(["jira/x/OPS-1"]), 2)] })));
    steps.push(sql(
        "UPDATE assistant_cases SET state='sending' WHERE source_key='slack/T11/C11/1.0'"
            .to_owned(),
    ));
    steps.push(observe(&later, json!({}), json!({})));
    let mut newest = slack("1.0", ask, "f21", json!({}));
    newest["source"] = source(&newest, json!({ "ts": "300" }));
    steps.push(observe(&newest, json!({}), json!({ "live": [jira], "model": [answer("supported", "No va", json!(["jira/x/OPS-1"]), 2)] })));
    let mut elsewhere = slack("14.0", "¿Revisás?", "f14", json!({}));
    elsewhere["source"] = source(&elsewhere, json!({ "channel": "C9" }));
    steps.push(observe(
        &elsewhere,
        json!({}),
        json!({ "lookup": [[evidence("m1", true)]] }),
    ));
    steps.push(json!({ "set": { "current": false } }));
    steps.push(observe(&slack("15.0", "¿Revisás?", "f15", json!({})), json!({}), json!({ "lookup": [[evidence("m1", true)]], "model": [answer("supported", "Ok", json!(["m1"]), 2)] })));
    steps.push(json!({ "set": { "current": true } }));
    steps.extend(dumps());
    steps
}

fn case(id: &str, kind: &str, state: &str, source: Value, extra: &str) -> Value {
    sql(format!(
        "INSERT INTO assistant_cases(id,project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,revision,updated_at,notify_after{}) VALUES('{id}','{PROJECT}','slack/T11/C11/{id}','{kind}','Caso {id}',5,'Motivo','{state}','{source}','[]','f','Borrador {id}',1,'{NOW}','{NOW}'{})",
        if extra.is_empty() {
            ""
        } else {
            ",send_id,sender_pid"
        },
        extra
    ))
}

fn thread_source(root: &str, extra: Value) -> Value {
    with(
        json!({ "connector_id": CONNECTOR, "channel": "C11", "team": "T11", "owner": "U11", "root": root }),
        extra,
    )
}

fn owner_steps() -> Vec<Value> {
    let mut steps = seed();
    for message in [
        "aceptar",
        "ACEPTAR.",
        "Envialo!",
        "enviálo",
        "send it",
        "approve",
        "aceptar ya",
        "no enviar",
        "mandalo?",
    ] {
        steps.push(json!({ "accepts": message }));
    }
    steps.extend([
        case("a", "slack", "open", thread_source("a", json!({})), ""),
        case(
            "b",
            "jira",
            "open",
            json!({ "jira_verification": "verified" }),
            "",
        ),
        case("c", "contract", "open", json!({}), ""),
        case("d", "slack", "handled", json!({}), ""),
    ]);
    for (n, (case, state)) in [
        ("a", "queued"),
        ("a", "running"),
        ("b", "blocked"),
        ("c", "paused"),
        ("a", "done"),
    ]
    .iter()
    .enumerate()
    {
        steps.push(sql(format!("INSERT INTO assistant_work(id,project_id,case_id,request_key,role,objective,state,scope,updated_at,lease_pid) VALUES('w{n}','{PROJECT}','{case}','k{n}','pm','o','{state}','{{\"version\":0}}','{NOW}',7)")));
    }
    let all = json!(["a", "b", "c", "d"]);
    steps.extend([
        json!({ "get": "a" }),
        json!({ "get": "b" }),
        json!({ "get": "nada" }),
        json!({ "dismiss": all }),
        json!({ "dump": WORK }),
        json!({ "restore": all }),
        json!({ "dump": WORK }),
        json!({ "set": { "jira": false } }),
        json!({ "dismiss": all }),
        json!({ "restore": all }),
        json!({ "set": { "jira": true } }),
        sql(format!("INSERT INTO assistant_source_cursors(project_id,source_key,scanned_at) VALUES('{PROJECT}','jira/verified','{NOW}')")),
        sql("UPDATE assistant_profiles SET config='{\"active\":true,\"jira_assignee_scope\":\"project\"}'".to_owned()),
        json!({ "restore": all }),
        json!({ "get": "b" }),
        case("s1", "slack", "sending", json!({}), ",'x',NULL"),
        case("s2", "slack", "sending", json!({}), ",'x',999999999"),
        case("s3", "slack", "sending", json!({}), ",'x',1"),
        json!({ "recover": true }),
    ]);
    steps.extend(dumps());
    steps
}

fn approve_steps() -> Vec<Value> {
    let mut steps = seed();
    let ask = "¿Confirmás la demo?";
    let open = |root: &str| {
        let signal = slack(root, ask, "f1", json!({}));
        observe(
            &signal,
            json!({}),
            json!({ "lookup": [[evidence("m1", true)]], "model": [answer("supported", "Sí, el jueves", json!(["m1"]), 3)] }),
        )
    };
    let approve = |root: &str, revision: u32, script: Value| {
        // The id is drawn by each side, so the case is renamed after it is observed.
        json!({ "approve": { "id": format!("case-{root}"), "revision": revision, "config": config() }, "script": script })
    };
    let rename = |root: &str| {
        sql(format!(
            "UPDATE assistant_cases SET id='case-{root}' WHERE source_key='slack/T11/C11/{root}'"
        ))
    };
    let signal = |root: &str| slack(root, ask, "f1", json!({}));
    let same = |root: &str| thread("f1", &signal(root), json!([]));
    let sources =
        |root: &str| json!({ "thread": [same(root)], "lookup": [[evidence("m1", true)]] });
    for root in ["1", "2", "3", "4", "5", "6", "7", "8", "9"] {
        steps.extend([
            open(root),
            sql("DELETE FROM assistant_messages".to_owned()),
            rename(root),
        ]);
    }
    let with_send = |root: &str, send: Value| with(sources(root), json!({ "send": [send] }));
    steps.extend([
        approve("1", 9, json!({})),
        approve("1", 1, with_send("1", json!("200.1"))),
        approve("1", 1, json!({})),
        approve("2", 1, json!({ "thread": [thread("otra", &signal("2"), json!([]))], "lookup": [[evidence("m1", true)]] })),
        approve("2", 2, json!({})),
        approve("3", 1, json!({ "thread": [same("3")], "lookup": [[evidence("m1", false)]] })),
        approve("4", 1, with_send("4", json!({ "rejected": "Slack dijo que no" }))),
        approve("5", 1, with_send("5", json!({ "fail": "se cortó" }))),
        approve("6", 1, json!({ "thread": [{ "messages": [], "fingerprint": "f1", "handled": true }], "lookup": [[evidence("m1", true)]] })),
    ]);
    steps.push(json!({ "set": { "current": false } }));
    steps.push(approve("7", 1, sources("7")));
    steps.push(json!({ "set": { "current": true } }));
    steps.push(sql("UPDATE assistant_profiles SET version=2".to_owned()));
    steps.push(approve("7", 1, sources("7")));
    steps.push(sql("UPDATE assistant_profiles SET version=1".to_owned()));
    steps.push(sql(
        "UPDATE assistant_cases SET source=json_set(source,'$.channel','C9') WHERE id='case-7'"
            .to_owned(),
    ));
    steps.push(approve("7", 1, sources("7")));
    steps.push(approve("1", 5, json!({})));
    // The thread no longer asks anything.
    steps.push(approve("9", 1, json!({ "thread": [{ "messages": [], "fingerprint": "f1", "handled": false }], "lookup": [[evidence("m1", true)]] })));
    // A draft backed by Jira alone does not read the memory again.
    let jira = live("verified", "Leído", json!([evidence("jira/x/OPS-4", true)]));
    steps.push(observe(
        &signal("j"),
        json!({}),
        json!({ "live": [jira], "model": [answer("supported", "Va", json!(["jira/x/OPS-4"]), 2)] }),
    ));
    steps.extend([
        sql("DELETE FROM assistant_messages".to_owned()),
        rename("j"),
    ]);
    steps.push(approve(
        "j",
        1,
        json!({ "thread": [same("j")], "live": [jira], "send": ["400.1"] }),
    ));
    // A draft backed by Jira and the memory reads both again.
    steps.push(observe(&signal("k"), json!({}), json!({ "live": [jira], "lookup": [[evidence("m1", true)]], "model": [answer("missing", "", json!([]), 2), answer("supported", "Va", json!(["m1"]), 2)] })));
    steps.extend([
        sql("DELETE FROM assistant_messages".to_owned()),
        rename("k"),
    ]);
    steps.push(approve("k", 1, json!({ "thread": [same("k")], "live": [jira], "lookup": [[evidence("m1", true)]], "send": ["500.1"] })));
    // A send that the thread later confirms.
    steps.push(sql(
        "UPDATE assistant_cases SET send_id='r8',state='uncertain' WHERE id='case-8'".to_owned(),
    ));
    steps.push(sql(
        "UPDATE assistant_cases SET state='open' WHERE id='case-8'".to_owned(),
    ));
    steps.push(approve("8", 1, json!({ "thread": [{ "messages": [{ "ts": "300.1", "client_msg_id": "r8", "text": "Sí" }], "fingerprint": "f1", "handled": true }], "lookup": [[evidence("m1", true)]] })));
    steps.extend(dumps());
    steps
}

const OTHER: &str = "22222222-1111-4111-8111-111111111111";

/// Name, provider, connector, status, entity data, speaker and projects of one message.
type Decoy<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    &'a str,
    &'a [&'a str],
);

/// Messages that each miss one condition of the examples of tone, all newer than the valid ones.
fn decoys() -> Vec<Value> {
    let other_connector = "bbbbbbbb-1111-4111-8111-111111111111";
    let mut steps = vec![
        sql(format!(
            "INSERT INTO entities(id,kind,title,data) VALUES('{OTHER}','project','Beta','{{}}')"
        )),
        sql(format!(
            "INSERT INTO connectors(id,provider,name,config,project_ids,enabled) VALUES('{other_connector}','slack','o','{{}}','[]',1)"
        )),
    ];
    for (id, value) in [("p-text", "\"false\""), ("p-flag", "false")] {
        steps.push(sql(format!("INSERT INTO entities(id,kind,title,data) VALUES('{id}','project','{id}','{{\"remote_processing\":{value}}}')")));
    }
    let in_c11 = r#"{"channel":"C11"}"#;
    let mine = [PROJECT];
    let rows: [Decoy; 11] = [
        (
            "project",
            "slack",
            CONNECTOR,
            "active",
            in_c11,
            "U11",
            &[OTHER],
        ),
        (
            "provider", "gmail", CONNECTOR, "active", in_c11, "U11", &mine,
        ),
        (
            "connector",
            "slack",
            other_connector,
            "active",
            in_c11,
            "U11",
            &mine,
        ),
        (
            "status",
            "slack",
            CONNECTOR,
            "tombstoned",
            in_c11,
            "U11",
            &mine,
        ),
        (
            "channel",
            "slack",
            CONNECTOR,
            "active",
            r#"{"channel":"C9"}"#,
            "U11",
            &mine,
        ),
        (
            "speaker", "slack", CONNECTOR, "active", in_c11, "U99", &mine,
        ),
        (
            "flag",
            "slack",
            CONNECTOR,
            "active",
            r#"{"channel":"C11","remote_processing":false}"#,
            "U11",
            &mine,
        ),
        (
            "text",
            "slack",
            CONNECTOR,
            "active",
            r#"{"channel":"C11","remote_processing":"false"}"#,
            "U11",
            &mine,
        ),
        (
            "shared-text",
            "slack",
            CONNECTOR,
            "active",
            in_c11,
            "U11",
            &[PROJECT, "p-text"],
        ),
        (
            "shared-flag",
            "slack",
            CONNECTOR,
            "active",
            in_c11,
            "U11",
            &[PROJECT, "p-flag"],
        ),
        (
            "allowed",
            "slack",
            CONNECTOR,
            "active",
            r#"{"channel":"C11","remote_processing":"true"}"#,
            "U11",
            &mine,
        ),
    ];
    for (n, (name, provider, connector, status, data, speaker, projects)) in rows.iter().enumerate()
    {
        steps.extend([
            sql(format!("INSERT INTO entities(id,kind,title,data) VALUES('e-{name}','message','m','{data}')")),
            sql(format!("INSERT INTO sources(id,entity_id,provider,account,external_id,connector_id,status) VALUES('s-{name}','e-{name}','{provider}','a','x-{name}','{connector}','{status}')")),
            sql(format!("INSERT INTO versions(id,source_id,content_hash,original_path) VALUES('v-{name}','s-{name}','h-{name}','p')")),
            sql(format!("UPDATE sources SET current_version_id='v-{name}' WHERE id='s-{name}'")),
            sql(format!("INSERT INTO fragments(id,version_id,ordinal,text,start_time,metadata) VALUES('f-{name}','v-{name}',0,'señuelo {name}','2026-09-{}T00:00:00.000Z','{{\"speaker_label\":\"{speaker}\"}}')", 10 + n)),
        ]);
        for project in *projects {
            steps.push(sql(format!("INSERT INTO fragment_projects(fragment_id,project_id) VALUES('f-{name}','{project}')")));
        }
    }
    // The same words twice are two examples.
    for n in [7, 8] {
        steps.push(sql(format!("INSERT INTO fragments(id,version_id,ordinal,text,start_time,metadata) VALUES('f{n}','v1',{n},'ejemplo 6','2026-09-30T00:00:0{n}.000Z','{{\"speaker_label\":\"U11\"}}')")));
        steps.push(sql(format!(
            "INSERT INTO fragment_projects(fragment_id,project_id) VALUES('f{n}','{PROJECT}')"
        )));
    }
    steps
}

/// What bounds a case: examples of tone, permission to leave the machine, when it is judged
/// again, and what a late change or a stop leaves unwritten.
fn guard_steps() -> Vec<Value> {
    let mut steps = seed();
    steps.extend(examples());
    steps.extend(decoys());
    let memory = |id: &str| json!([[evidence(id, true)]]);
    let ok = |id: &str| answer("supported", "Va", json!([id]), 2);
    let judged = |signal: &Value| {
        observe(
            signal,
            json!({}),
            json!({ "lookup": memory("m1"), "model": [ok("m1")] }),
        )
    };
    for (root, text) in [
        ("20.0", "¿Sale la demo?"),
        ("21.0", "¿Sigue abierto el presupuesto?"),
        ("22.0", "Mirá el ticket OPS-7"),
    ] {
        steps.push(judged(&slack(root, text, "f", json!({}))));
    }
    steps.extend(dumps());

    // Each restriction of an external model, and what is not one.
    let thread = r#"{"channel":"C11","thread_ts":"30.0","remote_processing":"false"}"#;
    steps.extend([
        sql(format!("INSERT INTO entities(id,kind,title,data) VALUES('e-thread','message','m','{thread}')")),
        sql(format!("INSERT INTO sources(id,entity_id,provider,account,external_id,connector_id,status) VALUES('s-thread','e-thread','slack','a','x-thread','{CONNECTOR}','active')")),
    ]);
    steps.push(judged(&slack("30.0", "¿Sale la demo?", "f", json!({}))));
    steps.push(judged(&slack("31.0", "¿Sale la demo?", "f", json!({}))));
    for (root, value) in [("32.0", "\"false\""), ("33.0", "\"true\"")] {
        steps.push(sql(format!(
            "UPDATE connectors SET config='{{\"remote_processing\":{value}}}' WHERE id='{CONNECTOR}'"
        )));
        steps.push(judged(&slack(root, "¿Sale la demo?", "f", json!({}))));
    }
    steps.push(sql(format!(
        "UPDATE connectors SET config='{{}}' WHERE id='{CONNECTOR}'"
    )));
    for (root, other) in [("34.0", "p-text"), ("35.0", OTHER)] {
        steps.push(sql(format!(
            "UPDATE connectors SET project_ids='[\"{PROJECT}\",\"{other}\"]' WHERE id='{CONNECTOR}'"
        )));
        steps.push(judged(&slack(root, "¿Sale la demo?", "f", json!({}))));
    }
    steps.extend(dumps());

    // A case that read the memory reads it again while its thread is the same.
    let jira = live("verified", "Leído", json!([evidence("jira/x/OPS-1", true)]));
    let e = slack("40.0", "Necesito la demo", "f", json!({}));
    steps.push(observe(&e, json!({}), json!({ "live": [jira], "lookup": memory("m3"), "model": [answer("missing", "", json!([]), 1), ok("m3")] })));
    steps.push(observe(
        &e,
        json!({}),
        json!({ "live": [jira], "lookup": memory("m4"), "model": [ok("m4")] }),
    ));
    // A failed judgement is due again from the hour on.
    let r = slack("41.0", "¿Revisás la demo?", "f", json!({}));
    steps.push(observe(
        &r,
        json!({}),
        json!({ "model": [{ "fail": "Sin créditos" }] }),
    ));
    steps.push(sql("UPDATE assistant_cases SET updated_at='2026-09-06T14:00:00.000Z' WHERE source_key='slack/T11/C11/41.0'".to_owned()));
    steps.push(observe(
        &r,
        json!({}),
        json!({ "model": [{ "fail": "otra vez" }] }),
    ));
    steps.extend(dumps());

    // A profile that changed version or was paused records nothing.
    steps.push(sql("UPDATE assistant_profiles SET version=2".to_owned()));
    steps.push(judged(&slack("42.0", "¿Sale la demo?", "f", json!({}))));
    steps.push(sql(
        "UPDATE assistant_profiles SET version=1,config='{\"active\":false}'".to_owned(),
    ));
    steps.push(judged(&slack("43.0", "¿Sale la demo?", "f", json!({}))));
    steps.push(sql(
        "UPDATE assistant_profiles SET config='{\"active\":true}'".to_owned(),
    ));

    // A case that changes while the model answers is not overwritten.
    let changed = |root: &str, ts: &str, fingerprint: &str| {
        let mut signal = slack(root, "¿Sale la demo?", fingerprint, json!({}));
        signal["source"] = source(&signal, json!({ "ts": ts }));
        signal
    };
    for (root, late) in [
        ("44.0", "revision=revision+1"),
        ("45.0", "state='sending'"),
        ("46.0", "state='uncertain'"),
    ] {
        steps.push(judged(&changed(root, "100.5", "f")));
        let after =
            format!("UPDATE assistant_cases SET {late} WHERE source_key='slack/T11/C11/{root}'");
        steps.push(observe(
            &changed(root, "200", "g"),
            json!({}),
            json!({ "lookup": memory("m1"), "model": [ok("m1")], "after_model": [after] }),
        ));
    }
    // A stop while the model answers records nothing.
    steps.push(observe(
        &slack("47.0", "¿Sale la demo?", "f", json!({})),
        json!({}),
        json!({ "lookup": memory("m1"), "model": [{ "fail": "cortado" }], "stop": ["model"] }),
    ));
    steps.extend(dumps());
    steps
}

/// A stop or a late change around the send of an approved reply.
fn late_send_steps() -> Vec<Value> {
    let mut steps = seed();
    let ask = "¿Confirmás la demo?";
    let roots = ["1", "2", "3", "4", "5"];
    for root in roots {
        steps.extend([
            observe(&slack(root, ask, "f1", json!({})), json!({}), json!({ "lookup": [[evidence("m1", true)]], "model": [answer("supported", "Sí", json!(["m1"]), 3)] })),
            sql("DELETE FROM assistant_messages".to_owned()),
            sql(format!("UPDATE assistant_cases SET id='case-{root}' WHERE source_key='slack/T11/C11/{root}'")),
        ]);
    }
    let approve = |root: &str, extra: Value| {
        let signal = slack(root, ask, "f1", json!({}));
        let script = with(
            json!({ "thread": [thread("f1", &signal, json!([]))], "lookup": [[evidence("m1", true)]] }),
            extra,
        );
        json!({ "approve": { "id": format!("case-{root}"), "revision": 1, "config": config() }, "script": script })
    };
    let late =
        |root: &str, set: &str| format!("UPDATE assistant_cases SET {set} WHERE id='case-{root}'");
    steps.extend([
        approve("1", json!({ "stop": ["lookup"], "send": ["200.1"] })),
        approve("2", json!({ "after_send": [late("2", "send_id='otro'")], "send": ["200.2"] })),
        approve("3", json!({ "after_send": [late("3", "send_id='otro'")], "send": [{ "rejected": "Slack dijo que no" }] })),
        approve("4", json!({ "after_send": [late("4", "send_id='otro'")], "send": [{ "fail": "se cortó" }] })),
        approve("5", json!({ "after_send": [late("5", "receipt='9.9'")], "send": ["200.5"] })),
    ]);
    steps.extend(dumps());
    steps
}

#[tokio::test(flavor = "multi_thread")]
async fn guards_of_a_case_match() {
    let lines = compare(&guard_steps()).await;
    assert!(
        lines
            .iter()
            .any(|l| l.contains("This operation was aborted"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn late_changes_around_a_send_match() {
    compare(&late_send_steps()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn observed_cases_match() {
    let lines = compare(&observe_steps()).await;
    assert!(lines.iter().any(|l| l.contains("Sigue abierto")));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_owner_does_matches() {
    compare(&owner_steps()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approved_replies_match() {
    let lines = compare(&approve_steps()).await;
    assert!(lines.iter().any(|l| l.contains("Enviado a Slack")));
}
