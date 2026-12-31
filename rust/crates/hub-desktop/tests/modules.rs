//! The modules of the desktop against the ones of 1.0.3, under a clock that only moves when told.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::modules as reference;
use hub_desktop::autostart_offer::{AutostartOffer, Offer};
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::modules::agents::ClaudeSession;
use hub_desktop::modules::assistants::AssistantNotices;
use hub_desktop::modules::schedules::{Parts, Schedules};
use hub_desktop::modules::{Host, Notice};
use hub_desktop::session::{Answered, Call, Core};
use hub_desktop::{BoxFuture, Clock};
use serde_json::{Value, json};
use tokio::time::Instant;

const STEP: Duration = Duration::from_millis(50);

fn start_of_time() -> i64 {
    hub_js::parse_date("2026-12-30T12:00:00.000Z").unwrap()
}

/// The core and the system, which write down what is asked of them.
struct World {
    began: Instant,
    trace: Mutex<Vec<Value>>,
    answers: Mutex<HashMap<String, Vec<Value>>>,
    /// `available` and `shows`.
    state: Mutex<HashMap<String, bool>>,
}

impl World {
    fn write(&self, entry: Vec<Value>) {
        let gone = u64::try_from(self.began.elapsed().as_millis()).unwrap();
        let entry = [vec![gone.into()], entry].concat();
        self.trace.lock().unwrap().push(entry.into());
    }

    fn is(&self, what: &str) -> bool {
        self.state.lock().unwrap().get(what) != Some(&false)
    }

    fn next(&self, path: &str) -> Value {
        let mut answers = self.answers.lock().unwrap();
        match answers.get_mut(path) {
            Some(queue) if queue.len() > 1 => queue.remove(0),
            Some(queue) => queue[0].clone(),
            None => json!({ "error": true }),
        }
    }
}

impl Core for World {
    fn call(&self, call: Call) -> BoxFuture<'_, Result<Answered, String>> {
        let body = call
            .body
            .map_or(Value::Null, |body| serde_json::from_str(&body).unwrap());
        let content = call.headers.first().map(|(_, value)| value.clone());
        self.write(vec![
            "call".into(),
            call.method.as_str().into(),
            call.path.clone().into(),
            body,
            content.into(),
        ]);
        let answer = self.next(call.path.split('?').next().unwrap());
        Box::pin(async move {
            if let Some(delay) = answer.get("delay") {
                tokio::time::sleep(Duration::from_millis(delay.as_u64().unwrap())).await;
            }
            if answer.get("error").is_some() {
                return Err("no core".to_owned());
            }
            let status = answer.get("status").map_or(200, |it| it.as_u64().unwrap());
            Ok(Answered {
                status: u16::try_from(status).unwrap(),
                body: match answer.get("raw") {
                    Some(raw) => raw.as_str().unwrap().to_owned(),
                    None => answer["body"].to_string(),
                },
            })
        })
    }
}

impl Host for World {
    fn is_available(&self) -> bool {
        self.is("available")
    }

    fn show(&self, notice: Notice) -> bool {
        let Notice { title, body, route } = notice;
        self.write(vec!["show".into(), title.into(), body.into(), route.into()]);
        self.is("shows")
    }
}

/// Writes down what is offered instead of asking.
struct Offered(Arc<World>);

impl Offer for Offered {
    fn is_enabled(&self) -> bool {
        false
    }
    fn enable(&self) {}
    fn was_offered(&self) -> bool {
        false
    }
    fn mark_offered(&self) {
        self.0.write(vec!["offer".into()]);
    }
    fn ask(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
}

struct Awake(Arc<World>);

impl Drop for Awake {
    fn drop(&mut self) {
        self.0.write(vec!["awake".into(), false.into()]);
    }
}

async fn settle() {
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
}

fn language(name: Option<&Value>) -> Language {
    if name == Some(&json!("en")) {
        Language::En
    } else {
        Language::Es
    }
}

async fn app(scenario: &Value) -> Vec<Value> {
    let world = Arc::new(World {
        began: Instant::now(),
        trace: Mutex::default(),
        answers: Mutex::new(serde_json::from_value(scenario["answers"].clone()).unwrap()),
        state: Mutex::default(),
    });
    let texts = Arc::new(Texts::new(language(scenario.get("language"))));
    let blocker = {
        let world = world.clone();
        Arc::new(move || {
            world.write(vec!["awake".into(), true.into()]);
            Box::new(Awake(world.clone())) as Box<dyn Any + Send>
        })
    };
    let began = world.began;
    let now: Clock =
        Arc::new(move || start_of_time() + i64::try_from(began.elapsed().as_millis()).unwrap());
    let schedules = Schedules::new(Parts {
        host: world.clone(),
        texts: texts.clone(),
        blocker,
        offer: Some(Arc::new(AutostartOffer::new(Arc::new(Offered(
            world.clone(),
        ))))),
        now,
    });
    let assistants = AssistantNotices::new(world.clone(), "consumer".to_owned());
    let agents = ClaudeSession::new(world.clone(), texts.clone());
    for step in scenario["steps"].as_array().unwrap() {
        let value = &step[1];
        match step[0].as_str().unwrap() {
            "advance" => {
                let whole = Duration::from_millis(value.as_u64().unwrap());
                for _ in 0..whole.as_millis().div_ceil(STEP.as_millis()) {
                    tokio::time::advance(STEP).await;
                    settle().await;
                }
            }
            "answer" => {
                let queue = serde_json::from_value(step[2].clone()).unwrap();
                let path = value.as_str().unwrap().to_owned();
                world.answers.lock().unwrap().insert(path, queue);
            }
            name @ ("available" | "shows") => {
                let mut state = world.state.lock().unwrap();
                state.insert(name.to_owned(), value.as_bool().unwrap());
            }
            "language" => texts.speak(language(Some(value))),
            name => match (value.as_str().unwrap(), name) {
                ("schedules", "start") => schedules.start(),
                ("schedules", "close") => schedules.close(),
                ("schedules", "wake") => schedules.wake(),
                ("assistants", "start") => assistants.start(),
                ("assistants", "close") => assistants.close(),
                ("agents", "start") => agents.start(),
                ("agents", "close") => agents.close(),
                other => panic!("{other:?}"),
            },
        }
        settle().await;
    }
    let trace = std::mem::take(&mut *world.trace.lock().unwrap());
    drop((schedules, assistants, agents));
    trace
}

/// What happens at the same moment has no order, and the consumer is another one each time.
fn in_order(trace: &[Value]) -> Vec<String> {
    let mut lines: Vec<(u64, String)> = trace
        .iter()
        .map(|entry| {
            let mut entry = entry.clone();
            if let Some(consumer) = entry.pointer_mut("/4/consumer") {
                assert!(consumer.is_string());
                *consumer = Value::Null;
            }
            (entry[0].as_u64().unwrap(), entry.to_string())
        })
        .collect();
    lines.sort();
    lines.into_iter().map(|(_, line)| line).collect()
}

fn event(seq: i64, kind: &str, actor: &str, more: &Value) -> Value {
    let mut event = json!({ "seq": seq, "type": kind, "actor_kind": actor, "schedule_id": null,
        "run_id": null, "title": null, "project_id": null });
    for (key, value) in more.as_object().unwrap() {
        event[key] = value.clone();
    }
    event
}

const FEED: &str = "/api/memory/schedules/feed";
const PREFERENCES: &str = "/api/automations";
const CLAIM: &str = "/api/assistants/notices/claim";
const SESSION: &str = "/api/memory/teams/claude-session";

fn schedules() -> Vec<Value> {
    let feed = |events: Vec<Value>, cursor: i64, runs: Value| json!({ "body": { "events": events, "cursor": cursor, "active_runs": runs } });
    let empty = |cursor: i64| feed(vec![], cursor, json!([]));
    let on = json!([{ "body": {} }]);
    let many = |kinds: &[&str]| {
        let events = kinds.iter().zip(11..);
        events
            .map(|(kind, seq)| event(seq, kind, "agent", &json!({ "title": "Una" })))
            .collect::<Vec<_>>()
    };
    let batch = |kinds: &[&str], language: &str| {
        json!({ "mode": "app", "language": language,
            "answers": { PREFERENCES: on, FEED: [empty(10), feed(many(kinds), 10, json!(null))] },
            "steps": [["start", "schedules"], ["advance", 11_000],
                ["answer", FEED, [empty(14)]], ["advance", 20_000]] })
    };
    let one = |more: Value, kind: &str, actor: &str| {
        let event = event(11, kind, actor, &more);
        json!({ "mode": "app",
            "answers": { PREFERENCES: on, FEED: [empty(10), feed(vec![event], 11, json!([])), empty(11)] },
            "steps": [["start", "schedules"], ["advance", 30_000]] })
    };
    let run =
        |id: &str, deadline: Value| json!({ "run_id": id, "phase": "x", "deadline_at": deadline });
    let awake = |runs: Vec<Value>, preferences: Value, wait: u64| {
        json!({ "mode": "app",
            "answers": { PREFERENCES: preferences, FEED: [feed(vec![], 1, runs.into())] },
            "steps": [["start", "schedules"], ["advance", wait], ["close", "schedules"], ["advance", 12_000]] })
    };
    let created = "schedule.created";
    vec![
        batch(&[created, created], "es"),
        batch(&[created, "schedule.updated"], "en"),
        batch(
            &[
                "schedule.cancelled",
                "schedule.cancelled",
                "schedule.cancelled",
            ],
            "en",
        ),
        batch(&["schedule.updated", "schedule.updated"], "es"),
        one(
            json!({ "title": "Brief", "schedule_id": "s-1" }),
            created,
            "agent",
        ),
        one(json!({ "schedule_id": "s-1" }), "schedule.updated", "agent"),
        one(json!({ "title": "Brief" }), "schedule.cancelled", "agent"),
        one(json!({ "title": "Brief" }), created, "human"),
        one(json!({ "title": "Brief" }), "schedule.updated", "system"),
        one(
            json!({ "run_id": "r-1", "artifact_kind": "brief", "title": "Lunes" }),
            "run.persisted",
            "system",
        ),
        one(
            json!({ "run_id": "r-1", "artifact_kind": "close" }),
            "run.persisted",
            "system",
        ),
        one(
            json!({ "run_id": "r-1", "artifact_kind": "other" }),
            "run.persisted",
            "system",
        ),
        one(
            json!({ "artifact_kind": "close" }),
            "run.persisted",
            "system",
        ),
        one(
            json!({ "run_id": "r-1", "artifact_kind": "close" }),
            "run.started",
            "agent",
        ),
        // What the person turned off, and what is not said.
        json!({ "mode": "app",
            "answers": {
                PREFERENCES: [{ "body": { "notify_schedule_created": false, "notify_delivery": false } },
                    { "body": { "notify_schedule_created": false } }, { "error": true }, { "raw": "{" },
                    { "body": null }],
                FEED: [empty(10), feed(many(&[created]), 11, json!([])),
                    feed(vec![event(12, "run.persisted", "system", &json!({ "run_id": "r", "artifact_kind": "brief" })),
                        event(13, created, "agent", &json!({}))], 13, json!([])),
                    feed(vec![event(9, created, "agent", &json!({})), event(14, created, "agent", &json!({}))], 2, json!([])),
                    feed(vec![event(15, created, "agent", &json!({}))], 15, json!([])), empty(15)],
            },
            "steps": [["start", "schedules"], ["advance", 70_000]] }),
        // The core fails, is slow or is not there, and the reading goes on from the same place.
        json!({ "mode": "app",
            "answers": {
                PREFERENCES: on,
                FEED: [{ "status": 500, "body": {} }, { "error": true }, empty(4), { "raw": "nothing" },
                    { "delay": 24_000, "body": { "events": many(&[created]), "cursor": 12 } }, empty(12)],
            },
            "steps": [["start", "schedules"], ["start", "schedules"], ["advance", 45_000], ["wake", "schedules"],
                ["advance", 30_000], ["available", false], ["advance", 25_000], ["wake", "schedules"],
                ["advance", 5_000], ["available", true], ["advance", 12_000], ["close", "schedules"],
                ["advance", 20_000], ["start", "schedules"], ["advance", 5_000]] }),
        // The computer wakes up several times in a row.
        json!({ "mode": "app",
            "answers": { PREFERENCES: on, FEED: [empty(1)], "/api/memory/schedules/kick": [{ "body": {} }, { "error": true }] },
            "steps": [["wake", "schedules"], ["advance", 2_000], ["wake", "schedules"], ["advance", 2_950],
                ["advance", 1_000], ["wake", "schedules"], ["advance", 4_000], ["wake", "schedules"],
                ["advance", 1_000], ["close", "schedules"], ["advance", 5_000]] }),
        // What was gathered is not told after the app closes.
        json!({ "mode": "app",
            "answers": { PREFERENCES: on, FEED: [empty(10), feed(many(&[created]), 11, json!([])), empty(11)] },
            "steps": [["start", "schedules"], ["advance", 12_000], ["close", "schedules"], ["advance", 30_000]] }),
        awake(
            vec![
                run("a", json!(null)),
                run("b", json!("2026-12-30T12:01:00.000Z")),
            ],
            on.clone(),
            25_000,
        ),
        awake(vec![run("a", json!(null))], on.clone(), 1_225_000),
        awake(
            vec![run("a", json!("2026-12-30T12:01:00.000Z"))],
            on.clone(),
            200_000,
        ),
        awake(
            vec![run("a", json!("2026-12-30T11:00:00.000Z"))],
            on.clone(),
            140_000,
        ),
        awake(
            vec![run("a", json!("never"))],
            json!([{ "error": true }]),
            15_000,
        ),
        awake(
            vec![run("a", json!(null))],
            json!([{ "body": { "keep_awake": false } }, { "body": {} }]),
            15_000,
        ),
        awake(
            vec![run("a", json!(null))],
            json!([{ "body": {} }, { "body": { "automations_enabled": false } }]),
            15_000,
        ),
        // A run ends, another begins, and one whose limit passed comes back later.
        json!({ "mode": "app",
            "answers": { PREFERENCES: on, FEED: [feed(vec![], 1, json!([run("a", json!("2026-12-30T11:00:00.000Z"))]))] },
            "steps": [["start", "schedules"], ["advance", 15_000],
                ["answer", FEED, [feed(vec![], 1, json!([run("a", json!(null)), run("b", json!(null))]))]], ["advance", 120_000],
                ["answer", FEED, [feed(vec![], 1, json!([run("a", json!(null))]))]], ["advance", 15_000],
                ["answer", FEED, [empty(1)]], ["advance", 10_000],
                ["answer", FEED, [feed(vec![], 1, json!([run("a", json!(null))]))]], ["advance", 10_000]] }),
    ]
}

fn notices() -> Vec<Value> {
    let notice = |id: &str, more: Value| {
        let mut notice = json!({ "id": id, "revision": 2, "route": "/assistants?notice=x",
            "title": "Hola", "body": "Texto" });
        for (key, value) in more.as_object().unwrap() {
            notice[key] = value.clone();
        }
        json!({ "body": { "items": [notice, { "id": "other" }] } })
    };
    let nothing = json!({ "body": { "items": [] } });
    let seen = "/api/assistants/notices/n1/seen";
    let scenario = |claims: Value, receipts: Value, steps: Value| json!({ "mode": "app", "answers": { CLAIM: claims, seen: receipts }, "steps": steps });
    let begin = json!(["start", "assistants"]);
    let one = notice("n1", json!({ "delivery_id": "d1" }));
    let taken = json!([{ "body": {} }]);
    vec![
        scenario(
            json!([one, nothing]),
            taken.clone(),
            json!([begin, ["advance", 31_000]]),
        ),
        scenario(
            json!([notice("n1", json!({})), nothing]),
            taken.clone(),
            json!([begin, ["advance", 16_000]]),
        ),
        // The receipt is not taken at first.
        scenario(
            json!([one, nothing]),
            json!([{ "status": 500, "body": {} }, { "error": true }, { "body": {} }]),
            json!([begin, ["advance", 46_000]]),
        ),
        // It could not be shown.
        scenario(
            json!([one, one, nothing]),
            taken.clone(),
            json!([
                ["shows", false],
                begin,
                ["advance", 14_000],
                ["shows", true],
                ["advance", 20_000]
            ]),
        ),
        scenario(
            json!([{ "status": 404, "body": {} }, { "raw": "{" }, { "body": {} }, { "error": true }, one, nothing]),
            taken.clone(),
            json!([begin, ["advance", 80_000]]),
        ),
        // The app closes, or the core stops, while the claim is on its way.
        scenario(
            json!([{ "delay": 5_000, "body": one["body"] }, nothing]),
            taken.clone(),
            json!([
                begin,
                ["advance", 1_000],
                ["close", "assistants"],
                ["advance", 20_000],
                begin,
                ["advance", 16_000]
            ]),
        ),
        scenario(
            json!([{ "delay": 5_000, "body": one["body"] }, nothing]),
            taken.clone(),
            json!([
                begin,
                ["advance", 1_000],
                ["available", false],
                ["advance", 20_000],
                ["available", true],
                ["advance", 16_000]
            ]),
        ),
        scenario(
            json!([one, nothing]),
            json!([{ "delay": 20_000, "status": 500, "body": {} }, { "body": {} }]),
            json!([begin, begin, ["advance", 50_000]]),
        ),
        // The module is off when it claims and again before it takes the receipt, and then on.
        scenario(
            json!([
                off("assistants"),
                off("assistants"),
                one,
                off("assistants"),
                nothing
            ]),
            json!([off("assistants"), off("assistants"), { "body": {} }]),
            json!([begin, ["advance", 110_000]]),
        ),
    ]
}

/// What the core answers on a route of a module that is off.
fn off(module: &str) -> Value {
    json!({ "status": 409, "body": { "code": "module_disabled", "module": module } })
}

fn sessions() -> Vec<Value> {
    let ended = |episode: Value, agents: &[&str], processing: Value, assistant: Value| {
        let agents: Vec<Value> = agents.iter().map(|name| json!({ "name": name })).collect();
        json!({ "body": { "state": "expired", "episode": episode, "agents": agents,
            "processing": processing, "assistant": assistant } })
    };
    let scenario = |answers: Value, language: &str| {
        json!({ "mode": "app", "language": language, "answers": { SESSION: answers },
            "steps": [["start", "agents"], ["advance", 46_000], ["close", "agents"], ["advance", 20_000]] })
    };
    let (yes, no) = (json!(true), json!(false));
    let mut scenarios = vec![
        scenario(
            json!([ended(json!("e1"), &["Ana", "Beto", "Ana"], no.clone(), no.clone()),
            ended(json!("e1"), &["Ana"], yes.clone(), yes.clone()), { "body": { "state": "ok", "agents": [] } },
            ended(json!("e2"), &["Ana"], no.clone(), no.clone())]),
            "es",
        ),
        scenario(
            json!([{ "status": 503, "body": {} }, { "raw": "" }, { "body": { "state": "expired", "episode": "e" } },
            ended(json!(null), &[], yes.clone(), no.clone())]),
            "es",
        ),
        scenario(
            json!([ended(json!(""), &["Ana"], yes.clone(), no.clone()),
            { "body": { "state": "ok", "episode": "e1", "agents": [], "processing": true } }]),
            "es",
        ),
    ];
    for language in ["es", "en"] {
        for (agents, processing, assistant) in [
            (&["Ana"][..], &yes, &no),
            (&["Ana"], &yes, &yes),
            (&["Ana"], &no, &yes),
            (&[], &yes, &no),
            (&[], &yes, &yes),
            (&[], &no, &yes),
            (&[], &no, &no),
            (&[], &json!(null), &json!(null)),
        ] {
            let answer = ended(json!("e1"), agents, processing.clone(), assistant.clone());
            scenarios.push(scenario(json!([answer]), language));
        }
    }
    // The module is off and then on again.
    let back = ended(json!("e3"), &["Ana"], yes.clone(), no.clone());
    scenarios.push(scenario(
        json!([off("agents"), off("agents"), back, off("agents")]),
        "es",
    ));
    let shown = ended(json!("e1"), &["Ana"], no.clone(), no);
    scenarios.push(json!({ "mode": "app", "answers": { SESSION: [shown] },
        "steps": [["shows", false], ["available", false], ["start", "agents"], ["advance", 16_000],
            ["available", true], ["advance", 15_000], ["shows", true], ["language", "en"], ["advance", 40_000]] }));
    scenarios
}

#[test]
fn the_modules_tell_the_person_what_1_0_3_tells() {
    let scenarios = [schedules(), notices(), sessions()].concat();
    let theirs = reference(&scenarios);
    let mut different = Vec::new();
    for (scenario, theirs) in scenarios.iter().zip(&theirs) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let ours = in_order(&runtime.block_on(app(scenario)));
        let theirs = in_order(theirs.as_array().unwrap());
        assert!(!theirs.is_empty(), "{scenario}");
        if ours != theirs {
            different.push(format!(
                "{scenario}\n-- ours\n{}\n-- 1.0.3\n{}",
                ours.join("\n"),
                theirs.join("\n")
            ));
        }
    }
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n\n"));
}
