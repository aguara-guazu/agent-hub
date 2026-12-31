//! The same orders to the same programs with this crate and with 1.0.3. The programs are simulated:
//! each follows its steps and notes what it is told. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use common::{
    difference, environment, fixtures, heard, in_json, is_there, joined, launcher, plain, prepare,
    processes, without_the_last,
};
use hub_fleet::fleet::{Fleet, KiroInfo, Observer, Start, Timing, Unopened};
use hub_fleet::launch::Environment;
use hub_fleet::status::{Cli, Fault, Status};
use serde_json::{Value, json};

const CLAUDE: &str = "claude_code";
const CODEX: &str = "codex_cli";
const KIRO: &str = "kiro";

#[derive(Default)]
struct Notes {
    events: Mutex<Vec<Value>>,
    told: Mutex<Vec<Value>>,
}

type Later<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl Observer for Notes {
    fn changed(&self, status: Status) -> Later<'_, Result<(), ()>> {
        self.events.lock().unwrap().push(status.to_value().into());
        Box::pin(async { Ok(()) })
    }
    fn told_by_kiro(&self, info: KiroInfo) {
        self.told.lock().unwrap().push(json!({
            "id": info.id,
            "native_id": info.conversation,
            "model": info.model,
            "update": info.update,
            "seq": info.seq,
            "at": info.at,
        }));
    }
    fn unopened(&self, _: Unopened) {}
    fn born(&self, _: u32) -> Later<'_, Option<String>> {
        Box::pin(async { None })
    }
}

struct Case {
    name: String,
    /// Of each time that the program is started.
    steps: Value,
    orders: Vec<Value>,
    timing: Value,
}

fn case(name: &str, steps: Value, orders: Value) -> Case {
    Case {
        name: name.to_owned(),
        steps,
        orders: orders.as_array().unwrap().clone(),
        timing: json!({}),
    }
}

impl Case {
    fn timing(mut self, timing: Value) -> Self {
        self.timing = timing;
        self
    }
}

fn start(cli: &str, more: Value) -> Value {
    let mut input = json!({
        "id": "uno",
        "cli": cli,
        "cwd": "$FOLDER",
        "model": "model-a",
        "prompt": "First message ñ 🦫",
    });
    let fields = input.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    json!(["start", input])
}

async fn until(fleet: &Fleet, id: &str, state: &str, gone: bool) {
    let limit = Instant::now() + Duration::from_secs(20);
    let there = |status: &Status| {
        status.state.as_str() == state && (!gone || status.known.cleanup_state.is_some())
    };
    while !fleet.status(id).as_ref().is_some_and(there) {
        let status = fleet.status(id);
        assert!(Instant::now() < limit, "{id} is not {state}: {status:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Windows ends a program without letting it note what it was just told: there it is ended once it
/// has nothing else to note.
async fn settled(environment: &Environment) {
    let log = PathBuf::from(&environment[OsStr::new("FAKE_LOG")]);
    let noted = || fs::metadata(&log).map_or(0, |file| file.len());
    let (mut known, mut since) = (noted(), Instant::now());
    while cfg!(windows) && since.elapsed() < Duration::from_millis(500) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if noted() != known {
            (known, since) = (noted(), Instant::now());
        }
    }
}

async fn run(fleet: &Fleet, order: &Value, environment: &Environment) -> Value {
    if matches!(order[0].as_str(), Some("stop" | "close")) {
        settled(environment).await;
    }
    let told = |status: Result<Status, Fault>| match status {
        // What it is by then depends on how fast the program was.
        Ok(status) => status.id.into(),
        Err(fault) => json!({ "refused": fault.0 }),
    };
    let text = |at: usize| order[at].as_str().unwrap_or_default().to_owned();
    let id = text(1);
    match text(0).as_str() {
        "start" => {
            let input = &order[1];
            let of = |name: &str| input[name].as_str().map(str::to_owned);
            let start = Start {
                id: of("id").unwrap(),
                cli: Cli::named(&of("cli").unwrap()).unwrap(),
                folder: of("cwd").unwrap().into(),
                model: of("model").unwrap(),
                effort: of("effort"),
                prompt: of("prompt").unwrap(),
                resumes: of("resume_id"),
                silent: input["resume_only"] == true,
                environment: environment.clone(),
            };
            told(fleet.start(start).await)
        }
        "send" => told(fleet.send(&id, &text(2)).await),
        "enqueue" => told(fleet.enqueue(&id, &text(2)).await),
        "answer" => {
            let asked = fleet.status(&id).and_then(|status| status.known.questions);
            let at = order[2].as_u64().unwrap() as usize;
            let question = asked.and_then(|asked| asked.get(at).map(|asked| asked.id.clone()));
            let question = question.unwrap_or_else(|| "none".into());
            told(fleet.answer(&id, &question, &order[3]).await)
        }
        "interrupt" => told(fleet.interrupt(&id).await),
        "stop" => told(fleet.stop(&id).await),
        "stop_again" => told(fleet.stop_again(&id).await),
        "until" => {
            until(fleet, &id, &text(2), false).await;
            Value::Null
        }
        "done" => {
            let log = PathBuf::from(&environment[OsStr::new("FAKE_LOG")]);
            let done = || fs::read_to_string(&log).unwrap().contains("\"done\"");
            let gone = || fleet.status(&id).unwrap().known.cleanup_state.is_some();
            while !gone() && !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // What it said last is still on its way, longer on Windows with the machine busy.
            let on_its_way = if cfg!(windows) { 1000 } else { 150 };
            tokio::time::sleep(Duration::from_millis(on_its_way)).await;
            if fleet.status(&id).unwrap().state.ended() {
                until(fleet, &id, "failed", true).await;
            }
            Value::Null
        }
        "failed" => {
            until(fleet, &id, "failed", true).await;
            Value::Null
        }
        "sleep" => {
            tokio::time::sleep(Duration::from_millis(order[1].as_u64().unwrap())).await;
            Value::Null
        }
        "status" => fleet.status(&id).map(|status| status.to_value()).into(),
        "activity" => match fleet.activity(&id, order[2].as_u64().unwrap_or_default()) {
            Some(activity) => activity.into(),
            None => json!({
                "supported": false,
                "reason": "native_transport_unavailable",
                "items": [],
                "next_cursor": 0,
            }),
        },
        "worked" => match fleet.worked_at(&id) {
            Some((at, turn)) => json!([at, turn]),
            None => Value::Null,
        },
        "live" => {
            let mut live: Vec<String> = fleet.live_ids().into_iter().collect();
            live.sort();
            json!(live)
        }
        "gone" => fleet.is_gone(&id).into(),
        "mid_turn" => fleet.takes_mid_turn(&id).into(),
        "close" => json!(fleet.close().await),
        name => panic!("unknown order {name}"),
    }
}

async fn compared(case: Case, base: Arc<PathBuf>) -> Option<String> {
    let folder = base.join(&case.name);
    prepare(&folder);
    fs::write(folder.join("steps.json"), case.steps.to_string()).unwrap();
    let orders = json!({ "orders": case.orders, "timing": case.timing }).to_string();
    let orders = orders.replace("$FOLDER", &in_json(&folder.join("work")));
    fs::write(folder.join("orders.json"), &orders).unwrap();

    let mut reference = tokio::process::Command::new("node");
    reference
        .arg(fixtures().join("fleet-reference.mjs"))
        .arg(&folder)
        .arg(env!("AGENTHUB_REFERENCE"))
        .env_clear()
        .envs(environment(&folder, "theirs"));
    let reference = tokio::spawn(async move { reference.output().await.unwrap() });

    let orders: Value = serde_json::from_str(&orders).unwrap();
    let mut timing = Timing::default();
    let of = |name: &str| case.timing[name].as_u64().map(Duration::from_millis);
    timing.request = of("request");
    timing.shutdown = of("shutdown").unwrap_or(timing.shutdown);
    let notes = Arc::new(Notes::default());
    let fleet = Fleet::new(launcher(), notes.clone(), timing);
    let environment = environment(&folder, "ours");
    let mut answers = Vec::new();
    for order in orders["orders"].as_array().unwrap() {
        answers.push(run(&fleet, order, &environment).await);
    }
    settled(&environment).await;
    fleet.close().await;
    let ours = json!({
        "answers": answers,
        "events": *notes.events.lock().unwrap(),
        "told": *notes.told.lock().unwrap(),
        "heard": heard(&folder, "ours"),
    });
    // Linux keeps a killed process until whoever took it in attends to it.
    let mut left = processes(&folder, "ours");
    for _ in 0..100 {
        left.retain(|process| is_there(*process));
        if left.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let reference = reference.await.unwrap();
    let error = String::from_utf8_lossy(&reference.stderr);
    if !reference.status.success() {
        return Some(format!("{}: the reference failed: {error}", case.name));
    }
    let theirs = fs::read_to_string(folder.join("theirs.json")).unwrap();
    let mut theirs: Value = serde_json::from_str(&theirs).unwrap();
    theirs["heard"] = heard(&folder, "theirs");
    if !left.is_empty() {
        return Some(format!("{}: {left:?} are still there", case.name));
    }
    // A packet without what it needs is ignored here, instead of ending the worker.
    if theirs.to_string().contains("fleet_dispatch_failed") {
        return None;
    }
    let (mut ours, mut theirs) = (plain(&ours), plain(&theirs));
    if cfg!(windows) {
        without_the_last(&mut ours["heard"], &mut theirs["heard"]);
    }
    // What a storm says last may be told before or after its stop is asked.
    if case.name.starts_with("storm-") {
        for side in [&mut ours, &mut theirs] {
            let events = side["events"].as_array_mut().unwrap().iter_mut();
            for event in events.filter(|event| event["state"] != "stopped") {
                let fields = event.as_object_mut().unwrap();
                fields.retain(|name, _| !name.starts_with("hub_signal"));
            }
        }
    }
    let steps = |side: &Value| {
        let event = |event: &Value| {
            let asked = event["questions"].as_array().map(Vec::len);
            let known = ["state", "error_code", "hub_signal", "cleanup_state"];
            format!("{:?} {asked:?}", known.map(|name| &event[name]))
        };
        let events = side["events"].as_array().unwrap().iter().map(event);
        events.collect::<Vec<_>>().join("\n      ")
    };
    let different = difference(&ours, &theirs, "")?;
    let (ours, theirs) = (steps(&ours), steps(&theirs));
    Some(format!(
        "{}: {different}\n    ours:\n      {ours}\n    theirs:\n      {theirs}",
        case.name
    ))
}

/// One group at a time: each case is two programs and one more for 1.0.3.
static TURN: Mutex<()> = Mutex::new(());

fn check(cases: Vec<Case>) {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let base = std::env::temp_dir().join(format!("hub-fleet-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&base).unwrap();
    // The programs see the folder without its links.
    let base = Arc::new(hub_js::path::realpath_promises(&base).unwrap());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let different: Vec<String> = runtime.block_on(async {
        let turns = Arc::new(tokio::sync::Semaphore::new(5));
        let mut running = Vec::new();
        for case in cases {
            let (turns, base) = (turns.clone(), base.clone());
            running.push(tokio::spawn(async move {
                let _turn = turns.acquire().await.unwrap();
                compared(case, base).await
            }));
        }
        let mut different = Vec::new();
        for case in running {
            different.extend(case.await.unwrap());
        }
        different
    });
    assert!(
        different.is_empty(),
        "{}\n{}",
        base.display(),
        different.join("\n\n")
    );
    fs::remove_dir_all(&*base).unwrap();
}

fn claude_begins() -> Value {
    json!([
        ["wait", { "type": "user" }, "first"],
        ["say", { "type": "system", "subtype": "init", "session_id": "$session" }],
    ])
}

/// Whoever waits for a busy agent has this time to see it.
const TURN_MS: u32 = 200;

fn claude_ends(id: &str) -> Value {
    json!([["sleep", TURN_MS], ["say", {
        "type": "result", "subtype": "success", "is_error": false, "session_id": "$session", "uuid": id,
    }]])
}

fn asks(id: &str, questions: Value) -> Value {
    json!([["say", {
        "type": "control_request",
        "request_id": id,
        "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": { "questions": questions } },
    }]])
}

fn colours() -> Value {
    json!([{
        "header": "Colour", "question": "Which one?", "multiSelect": true,
        "options": [{ "label": "Red", "description": "Warm" }, { "label": "Blue", "description": "" }],
    }])
}

#[test]
fn claude_code_is_led_as_in_1_0_3() {
    let turn = || joined([claude_begins(), claude_ends("r1")]);
    let own = |packet: Value| {
        let mut packet = packet;
        packet["session_id"] = json!("$session");
        json!([["say", packet]])
    };
    let looks = json!([
        ["status", "uno"],
        ["activity", "uno", 0],
        ["worked", "uno"],
        ["live"],
        ["gone", "uno"],
        ["mid_turn", "uno"]
    ]);
    check(vec![
        case(
            "two-turns",
            json!([joined([
                turn(),
                json!([["wait", { "type": "user" }]]),
                own(
                    json!({ "type": "stream_event", "event": { "type": "message_start", "message": { "id": "m1" } } })
                ),
                own(
                    json!({ "type": "stream_event", "event": { "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "Hel" } } })
                ),
                own(
                    json!({ "type": "stream_event", "event": { "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "lo" } } })
                ),
                own(
                    json!({ "type": "assistant", "message": { "id": "m1", "content": [
                    { "type": "text", "text": "Hello" },
                    { "type": "tool_use", "name": "Bash", "input": { "command": "ls -la", "token": "abc" } },
                    { "type": "tool_use", "name": "AskUserQuestion", "input": {} },
                ] } })
                ),
                own(
                    json!({ "type": "user", "message": { "id": "m2", "content": [
                    { "type": "tool_result", "content": "a\nb" },
                    { "type": "tool_result", "content": [{ "type": "text", "text": "c" }, { "type": "image" }] },
                ] } })
                ),
                claude_ends("r2"),
            ])]),
            joined([
                json!([
                    start(CLAUDE, json!({ "effort": "high" })),
                    ["until", "uno", "idle"]
                ]),
                looks.clone(),
                json!([
                    ["send", "uno", "Second one"],
                    ["until", "uno", "busy"],
                    ["until", "uno", "idle"]
                ]),
                looks.clone(),
                json!([
                    ["activity", "uno", 3],
                    ["interrupt", "uno"],
                    ["stop", "uno"],
                    ["stop", "uno"],
                    ["send", "uno", "late"],
                    ["close"]
                ]),
                looks.clone(),
            ]),
        ),
        case(
            "resumed",
            json!([turn()]),
            json!([
                start(
                    CLAUDE,
                    json!({ "resume_id": "0b8ad4c6-8c79-4f0a-9f43-6f8f6d1d2b11" })
                ),
                ["until", "uno", "idle"],
                ["status", "uno"]
            ]),
        ),
        case(
            "another-conversation",
            json!([[["wait", { "type": "user" }], ["say", { "type": "system", "subtype": "init", "session_id": "other" }]]]),
            json!([
                start(CLAUDE, json!({})),
                ["status", "uno"],
                ["live"],
                ["gone", "uno"]
            ]),
        ),
        case(
            "result-of-another",
            json!([joined([
                claude_begins(),
                json!([["say", { "type": "result", "subtype": "success", "session_id": "other" }]])
            ])]),
            json!([
                start(CLAUDE, json!({})),
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "login-expired",
            json!([joined([
                claude_begins(),
                own(
                    json!({ "type": "assistant", "error": "authentication_failed", "message": { "id": "m1", "content": [{ "type": "text", "text": "Please run /login" }] } })
                ),
                own(
                    json!({ "type": "result", "subtype": "success", "is_error": true, "uuid": "r1" })
                ),
            ])]),
            json!([
                start(CLAUDE, json!({})),
                ["failed", "uno"],
                ["status", "uno"],
                ["activity", "uno", 0]
            ]),
        ),
        case(
            "error-without-cause",
            json!([joined([
                claude_begins(),
                own(json!({ "type": "result", "subtype": "error_max_turns", "uuid": "r1" }))
            ])]),
            json!([
                start(CLAUDE, json!({})),
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "questions",
            json!([joined([
                claude_begins(),
                asks("q-1", colours()),
                asks("q-1", colours()),
                asks("q-2", json!([{ "header": "", "question": "No header" }])),
                asks(
                    "q-3",
                    json!([{ "header": "Name", "question": "Which name?", "options": null }])
                ),
                json!([
                    ["say", { "type": "control_request", "request_id": "t-1", "request": { "subtype": "can_use_tool", "tool_name": "Bash", "input": {} } }],
                    ["say", { "type": "control_request", "request_id": "t-2", "request": { "subtype": "other" } }],
                    ["wait", { "type": "control_response", "response": { "request_id": "q-1" } }],
                    ["sleep", TURN_MS],
                    ["say", { "type": "control_cancel_request", "request_id": "q-3" }],
                    ["wait", { "type": "control_request" }],
                ]),
                claude_ends("r1"),
            ])]),
            json!([
                start(CLAUDE, json!({})),
                ["until", "uno", "waiting_input"],
                ["sleep", 300],
                ["status", "uno"],
                ["worked", "uno"],
                ["answer", "uno", 0, { "q1": { "answers": [] } }],
                ["answer", "uno", 0, { "q2": { "answers": ["Red"] } }],
                ["answer", "uno", 0, { "q1": { "answers": ["Red"] }, "q2": { "answers": ["Red"] } }],
                ["answer", "uno", 7, { "q1": { "answers": ["Red"] } }],
                ["send", "uno", "not now"],
                ["enqueue", "uno", "not here"],
                ["answer", "uno", 0, { "q1": { "answers": ["Red", "something else"] } }],
                ["until", "uno", "busy"],
                ["status", "uno"],
                ["interrupt", "uno"],
                ["until", "uno", "idle"],
                ["status", "uno"],
            ]),
        ),
        case(
            "invalid-lines",
            json!([joined([
                claude_begins(),
                json!([["raw", "\n  \n"], ["raw", "not json\n"]])
            ])]),
            json!([
                start(CLAUDE, json!({})),
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "an-array",
            json!([joined([claude_begins(), json!([["raw", "[1]\n"]])])]),
            json!([
                start(CLAUDE, json!({})),
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "too-long",
            json!([joined([claude_begins(), json!([["long", 8_388_609]])])]),
            json!([
                start(CLAUDE, json!({})),
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "in-pieces",
            json!([joined([
                claude_begins(),
                json!([
                    ["raw", "{\"type\":\"assistant\",\"uu"],
                    ["sleep", 50],
                    ["raw", "id\":\"m\",\"session_id\":\"x\"}\r\n"]
                ]),
                claude_ends("r1"),
            ])]),
            json!([
                start(CLAUDE, json!({})),
                ["until", "uno", "idle"],
                ["status", "uno"]
            ]),
        ),
        case(
            "leaves-by-itself",
            json!([joined([
                turn(),
                json!([["wait", { "type": "user" }], ["warn", "Error: 429 rate limit"], ["sleep", 50], ["exit", 3]])
            ])]),
            json!([
                start(CLAUDE, json!({})),
                ["until", "uno", "idle"],
                ["send", "uno", "go"],
                ["failed", "uno"],
                ["status", "uno"],
                ["gone", "uno"],
                ["stop", "uno"],
            ]),
        ),
        case(
            "killed-by-another",
            json!([joined([
                turn(),
                json!([["wait", { "type": "user" }], ["signal", "SIGKILL"]])
            ])]),
            json!([
                start(CLAUDE, json!({})),
                ["until", "uno", "idle"],
                ["send", "uno", "go"],
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "never-ready",
            json!([[["wait", { "type": "user" }]]]),
            json!([start(CLAUDE, json!({})), ["status", "uno"], ["gone", "uno"]]),
        )
        .timing(json!({ "request": 3000 })),
        case(
            "started-again",
            json!([turn(), turn()]),
            json!([
                start(CLAUDE, json!({})),
                ["until", "uno", "idle"],
                start(CLAUDE, json!({})),
                ["stop", "uno"],
                start(CLAUDE, json!({ "model": "model-b" })),
                ["until", "uno", "idle"],
                ["status", "uno"],
                ["activity", "uno", 0],
                ["close"],
                start(CLAUDE, json!({})),
            ]),
        ),
        case(
            "stubborn",
            json!([joined([json!([["stubborn"], ["child"]]), turn()])]),
            json!([
                start(CLAUDE, json!({})),
                ["until", "uno", "idle"],
                ["stop", "uno"],
                ["gone", "uno"],
                ["stop_again", "uno"]
            ]),
        ),
        case(
            "unknown",
            json!([]),
            joined([
                looks,
                json!([
                    ["send", "uno", "a"],
                    ["enqueue", "uno", "a"],
                    ["interrupt", "uno"],
                    ["stop", "uno"],
                    ["stop_again", "uno"],
                    ["answer", "uno", 0, {}],
                    start(CLAUDE, json!({ "cwd": "relative" })),
                    start(CLAUDE, json!({ "model": "" })),
                    start(CLAUDE, json!({ "resume_only": true })),
                    start(CODEX, json!({ "resume_only": true, "resume_id": "x" })),
                    ["live"]
                ]),
            ]),
        ),
    ]);
}

/// Without anything right behind: 1.0.3 would hear that before it goes on with the answer.
fn replies(method: &str, result: Value) -> Value {
    json!([
        ["wait", { "method": method }], ["say", { "id": "$last.id", "result": result }], ["sleep", 60],
    ])
}

fn refuses(method: &str, error: Value) -> Value {
    json!([["wait", { "method": method }], ["say", { "id": "$last.id", "error": error }]])
}

fn tells(method: &str, params: Value) -> Value {
    json!([["say", { "method": method, "params": params }]])
}

fn codex_opens() -> Value {
    joined([
        replies("initialize", json!({})),
        json!([["wait", { "method": "initialized" }]]),
        replies("thread/start", json!({ "thread": { "id": "T1" } })),
    ])
}

fn codex_begins(turn: &str) -> Value {
    replies(
        "turn/start",
        json!({ "turn": { "id": turn, "status": "inProgress" } }),
    )
}

fn codex_ends(turn: &str, status: &str) -> Value {
    let told = tells(
        "turn/completed",
        json!({ "threadId": "T1", "turn": { "id": turn, "status": status } }),
    );
    joined([json!([["sleep", TURN_MS]]), told])
}

fn item(method: &str, turn: &str, item: Value) -> Value {
    tells(
        method,
        json!({ "threadId": "T1", "turnId": turn, "item": item }),
    )
}

fn looks() -> Value {
    json!([
        ["status", "uno"],
        ["activity", "uno", 0],
        ["worked", "uno"],
        ["live"],
        ["gone", "uno"],
        ["mid_turn", "uno"],
    ])
}

fn failed(cli: &str) -> Value {
    joined([json!([start(cli, json!({})), ["failed", "uno"]]), looks()])
}

#[test]
fn codex_is_led_as_in_1_0_3() {
    let begins = || joined([codex_opens(), codex_begins("t1")]);
    let fails = |name: &str, steps: Value| case(name, json!([steps]), failed(CODEX));
    let ask = |id: Value, more: Value| {
        let mut params = json!({
            "threadId": "T1", "turnId": "t1", "questions": [
                { "id": "key", "header": "Key", "question": "Which key?", "isSecret": true, "options": null },
                { "id": "way", "header": "Way", "question": "Which way?", "isOther": true, "options": [{ "label": "A", "description": "a" }] },
            ],
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        json!([["say", { "id": id, "method": "item/tool/requestUserInput", "params": params }]])
    };
    let answers =
        json!({ "key": { "answers": ["very secret"] }, "way": { "answers": ["A", "b"] } });
    check(vec![
        case(
            "codex-turns",
            json!([joined([
                begins(),
                item(
                    "item/started",
                    "t1",
                    json!({ "id": "i1", "type": "commandExecution", "command": "ls -la --password=hunter22" })
                ),
                tells(
                    "item/commandExecution/outputDelta",
                    json!({ "threadId": "T1", "turnId": "t1", "itemId": "i1", "delta": "one\n" })
                ),
                tells(
                    "item/commandExecution/outputDelta",
                    json!({ "threadId": "T1", "turnId": "t1", "itemId": "i1", "delta": "two" })
                ),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i1", "type": "commandExecution", "command": "ls -la", "aggregatedOutput": "one\ntwo\n" })
                ),
                tells(
                    "item/agentMessage/delta",
                    json!({ "threadId": "T1", "turnId": "t1", "itemId": "i2", "delta": "Hi" })
                ),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i2", "type": "agentMessage", "text": "Hi there" })
                ),
                item(
                    "item/started",
                    "t1",
                    json!({ "id": "i3", "type": "mcpToolCall", "server": "hub", "tool": "memory_search", "arguments": { "q": "x", "limit": 3 } })
                ),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i3", "type": "mcpToolCall", "server": "hub", "tool": "memory_search", "arguments": { "q": "x" }, "result": { "content": [{ "type": "text", "text": "r1" }, { "type": "text", "text": "r2" }] } })
                ),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i4", "type": "dynamicToolCall", "namespace": null, "tool": "other", "arguments": null, "contentItems": [{ "type": "inputText", "text": "d" }, { "type": "text", "text": "no" }] })
                ),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i5", "type": "fileChange", "changes": [{ "kind": { "type": "update" }, "path": "a.rs", "diff": "+x" }, { "kind": { "type": "odd" }, "path": "b", "diff": "" }] })
                ),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i6", "type": "webSearch", "query": "q", "action": { "type": "search", "query": "q", "queries": ["q", "p", 4] } })
                ),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i7", "type": "webSearch", "query": "q", "action": { "type": "findInPage", "url": "u", "pattern": "p" } })
                ),
                item(
                    "item/completed",
                    "t0",
                    json!({ "id": "i8", "type": "agentMessage", "text": "of another turn" })
                ),
                tells(
                    "item/agentMessage/delta",
                    json!({ "threadId": "other", "turnId": "t1", "itemId": "i9", "delta": "not mine" })
                ),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i10", "type": "reasoning", "text": "hidden" })
                ),
                json!([["wait", { "method": "turn/steer" }], ["say", { "id": "$last.id", "result": { "turnId": "t1" } }]]),
                codex_ends("t0", "completed"),
                json!([["wait", { "method": "turn/interrupt" }], ["say", { "id": "$last.id", "result": {} }]]),
                codex_ends("t1", "interrupted"),
                codex_ends("t1", "completed"),
                replies(
                    "turn/start",
                    json!({ "turn": { "id": "t2", "status": "completed" } })
                ),
                tells(
                    "turn/started",
                    json!({ "threadId": "T1", "turn": { "id": "t2" } })
                ),
                json!([["wait", { "method": "turn/start" }], ["say", { "method": "turn/started", "params": { "threadId": "T1", "turn": { "id": "t3" } } }], ["sleep", 60], ["say", { "id": "$last.id", "result": { "turn": { "id": "t3", "status": "inProgress" } } }]]),
            ])]),
            joined([
                json!([
                    start(CODEX, json!({ "effort": "low" })),
                    ["until", "uno", "busy"],
                    ["sleep", 400]
                ]),
                looks(),
                json!([
                    ["send", "uno", "no"],
                    ["enqueue", "uno", ""],
                    ["enqueue", "uno", "a\u{0}b"],
                    ["enqueue", "uno", "x".repeat(24_001)],
                    ["enqueue", "uno", "more"],
                    ["interrupt", "uno"],
                    ["until", "uno", "idle"]
                ]),
                looks(),
                json!([
                    ["enqueue", "uno", "late"],
                    ["interrupt", "uno"],
                    ["send", "uno", "two"],
                    ["status", "uno"],
                    ["send", "uno", "three"],
                    ["status", "uno"],
                    ["activity", "uno", 12]
                ]),
            ]),
        ),
        case(
            "codex-resumed",
            json!([joined([
                replies("initialize", json!({})),
                replies("thread/resume", json!({ "thread": { "id": "T1" } })),
                codex_begins("t1"),
                codex_ends("t1", "completed"),
            ])]),
            json!([
                start(CODEX, json!({ "resume_id": "T1" })),
                ["until", "uno", "idle"],
                ["status", "uno"]
            ]),
        ),
        case(
            "codex-resumed-another",
            json!([joined([
                replies("initialize", json!({})),
                replies("thread/resume", json!({ "thread": { "id": "T2" } }))
            ])]),
            json!([
                start(CODEX, json!({ "resume_id": "T1" })),
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "codex-ends-before-answering",
            json!([joined([
                codex_opens(),
                json!([
                    ["wait", { "method": "turn/start" }],
                    ["say", { "method": "turn/started", "params": { "threadId": "T1", "turn": { "id": "t1" } } }],
                    ["say", { "method": "turn/completed", "params": { "threadId": "T1", "turn": { "id": "t1", "status": "completed" } } }],
                    ["say", { "id": "$last.id", "result": { "turn": { "id": "t1", "status": "inProgress" } } }],
                ]),
            ])]),
            json!([
                start(CODEX, json!({})),
                ["until", "uno", "idle"],
                ["status", "uno"]
            ]),
        ),
        fails(
            "codex-refused",
            joined([
                replies("initialize", json!({})),
                refuses("thread/start", json!({ "code": -32000, "message": "no" })),
            ]),
        ),
        fails(
            "codex-without-thread",
            joined([
                replies("initialize", json!({})),
                replies("thread/start", json!({ "thread": {} })),
            ]),
        ),
        fails(
            "codex-without-turn",
            joined([codex_opens(), replies("turn/start", json!({ "turn": {} }))]),
        ),
        fails(
            "codex-refuses-the-turn",
            joined([codex_opens(), refuses("turn/start", json!({ "code": 1 }))]),
        ),
        fails(
            "codex-turn-failed",
            joined([
                codex_opens(),
                replies(
                    "turn/start",
                    json!({ "turn": { "id": "t1", "status": "failed", "error": { "codexErrorInfo": "usageLimitExceeded" } } }),
                ),
            ]),
        ),
        fails(
            "codex-quota",
            joined([
                begins(),
                tells(
                    "error",
                    json!({ "threadId": "T1", "willRetry": true, "error": { "codexErrorInfo": "usageLimitExceeded" } }),
                ),
                tells(
                    "error",
                    json!({ "threadId": "T1", "turnId": "t1", "willRetry": false, "error": { "codexErrorInfo": "usageLimitExceeded" } }),
                ),
            ]),
        ),
        fails(
            "codex-other-error",
            joined([
                begins(),
                tells(
                    "error",
                    json!({ "threadId": "T1", "willRetry": false, "error": { "codexErrorInfo": { "httpConnectionFailed": {} } } }),
                ),
            ]),
        ),
        fails(
            "codex-turn-fails-later",
            joined([
                begins(),
                tells(
                    "turn/completed",
                    json!({ "threadId": "T1", "turn": { "id": "t1", "status": "failed", "error": { "codexErrorInfo": "usageLimitExceeded" } } }),
                ),
            ]),
        ),
        fails(
            "codex-odd-status",
            joined([begins(), codex_ends("t1", "odd")]),
        ),
        fails(
            "codex-asks-for-permission",
            joined([
                begins(),
                json!([["say", { "id": 7, "method": "item/commandExecution/requestApproval", "params": {} }]]),
            ]),
        ),
        fails(
            "codex-leaves",
            joined([
                replies("initialize", json!({})),
                json!([
                    ["warn", "unauthorized: please login"],
                    ["wait", { "method": "thread/start" }],
                    ["exit", 1]
                ]),
            ]),
        ),
        fails("codex-leaves-at-once", json!([["exit", 0]])),
        case("codex-silent", json!([[["sleep", 1]]]), failed(CODEX))
            .timing(json!({ "request": 8000 })),
        case(
            "codex-steers",
            json!([joined([
                begins(),
                refuses("turn/steer", json!({ "code": 1 })),
                replies("turn/steer", json!({ "turnId": "t9" })),
            ])]),
            json!([
                start(CODEX, json!({})),
                ["until", "uno", "busy"],
                ["enqueue", "uno", "one"],
                ["enqueue", "uno", "two"],
                ["enqueue", "uno", "three"],
                ["status", "uno"],
                ["activity", "uno", 0],
            ]),
        )
        .timing(json!({ "request": 3000 })),
        case(
            "codex-questions",
            json!([joined([
                begins(),
                ask(json!(11), json!({})),
                ask(json!(11), json!({})),
                ask(json!("twelve"), json!({ "isBlocking": false })),
                ask(json!(13), json!({ "turnId": "t9" })),
                ask(json!(14), json!({ "threadId": "other" })),
                ask(json!(15), json!({ "questions": [] })),
                ask(
                    json!(16),
                    json!({ "questions": [{ "id": "constructor", "header": "a", "question": "b" }] })
                ),
                ask(
                    json!(17),
                    json!({ "questions": [{ "id": "a", "header": "a", "question": "b" }, { "id": "a", "header": "a", "question": "b" }] })
                ),
                json!([["wait", { "id": 11 }], ["say", { "method": "serverRequest/resolved", "params": { "threadId": "T1", "requestId": 11 } }]]),
                json!([["wait", { "id": "twelve" }], ["sleep", 400]]),
                item(
                    "item/completed",
                    "t1",
                    json!({ "id": "i2", "type": "agentMessage", "text": "the key is very secret, ok" })
                ),
                codex_ends("t1", "completed"),
            ])]),
            json!([
                start(CODEX, json!({})), ["until", "uno", "waiting_input"], ["sleep", 400], ["status", "uno"], ["enqueue", "uno", "no"],
                ["answer", "uno", 0, { "key": { "answers": ["very secret"] } }], ["answer", "uno", 0, { "key": { "answers": ["a\u{0}"] }, "way": { "answers": ["A"] } }],
                ["answer", "uno", 0, answers], ["until", "uno", "busy"], ["status", "uno"], ["answer", "uno", 0, answers], ["until", "uno", "idle"],
                ["status", "uno"], ["activity", "uno", 0],
            ]),
        ),
        case(
            "codex-withdraws",
            json!([joined([
                begins(),
                ask(json!(11), json!({})),
                json!([["sleep", 300]]),
                tells(
                    "serverRequest/resolved",
                    json!({ "threadId": "T1", "requestId": 11 })
                )
            ])]),
            json!([
                start(CODEX, json!({})),
                ["until", "uno", "waiting_input"],
                ["until", "uno", "busy"],
                ["status", "uno"],
                ["interrupt", "uno"],
                ["stop", "uno"]
            ]),
        )
        .timing(json!({ "request": 3000 })),
        case(
            "codex-ends-with-a-question",
            json!([joined([
                begins(),
                ask(json!(11), json!({})),
                json!([["sleep", 200]]),
                codex_ends("t1", "completed")
            ])]),
            json!([
                start(CODEX, json!({})),
                ["until", "uno", "waiting_input"],
                ["until", "uno", "idle"],
                ["status", "uno"],
                ["answer", "uno", 0, answers]
            ]),
        ),
    ]);
}

fn kiro_opens() -> Value {
    replies(
        "initialize",
        json!({ "agentCapabilities": { "loadSession": true } }),
    )
}

fn offers(model: &str, effort: &str, autopilot: &str) -> Value {
    let values = |values: &[&str]| {
        json!(
            values
                .iter()
                .map(|value| json!({ "value": value, "name": value }))
                .collect::<Vec<_>>()
        )
    };
    json!([
        { "id": "model", "currentValue": model, "options": values(&["model-a", "model-b"]) },
        { "id": "effortLevel", "currentValue": effort, "options": values(&["low", "high"]) },
        { "id": "autopilot", "currentValue": autopilot, "options": values(&["on", "off"]) },
    ])
}

fn kiro_sets(model: &str, effort: &str, autopilot: &str) -> Value {
    replies(
        "session/set_config_option",
        json!({ "configOptions": offers(model, effort, autopilot) }),
    )
}

fn kiro_opened() -> Value {
    joined([
        kiro_opens(),
        replies(
            "session/new",
            json!({ "sessionId": "sess_1", "configOptions": offers("model-a", "low", "on") }),
        ),
    ])
}

fn updates(update: Value) -> Value {
    tells(
        "session/update",
        json!({ "sessionId": "sess_1", "update": update }),
    )
}

fn kiro_ends(reason: &str) -> Value {
    json!([["sleep", TURN_MS], ["say", { "id": "$prompt.id", "result": { "stopReason": reason } }]])
}

#[test]
fn kiro_is_led_as_in_1_0_3() {
    let prompted = || json!([["wait", { "method": "session/prompt" }, "prompt"]]);
    let fails = |name: &str, steps: Value| case(name, json!([steps]), failed(KIRO));
    let effort = |name: &str, steps: Value| {
        let orders = joined([
            json!([start(KIRO, json!({ "effort": "high" })), ["failed", "uno"]]),
            looks(),
        ]);
        case(name, json!([steps]), orders)
    };
    let text = |text: &str| {
        updates(
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
        )
    };
    let permission = |id: Value, session: &str, options: Value| json!([["say", { "id": id, "method": "session/request_permission", "params": { "sessionId": session, "options": options } }]]);
    let once = json!([{ "kind": "allow_always", "optionId": "always" }, { "kind": "allow_once", "optionId": "once" }]);
    let resumes =
        |id: &str, silent: bool| start(KIRO, json!({ "resume_id": id, "resume_only": silent }));
    let old = "0b8ad4c6-8c79-4f0a-9f43-6f8f6d1d2b11";
    check(vec![
        case(
            "kiro-turns",
            json!([joined([
                kiro_opened(),
                kiro_sets("model-a", "high", "on"),
                prompted(),
                text("Hel"),
                text("lo"),
                updates(
                    json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Run", "rawInput": { "command": "ls", "api_key": "abcdef123456" } })
                ),
                updates(
                    json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress", "content": [{ "type": "content", "content": { "type": "text", "text": "not yet" } }] })
                ),
                updates(
                    json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "content": [{ "type": "content", "content": { "type": "text", "text": "one" } }, { "type": "diff" }, { "type": "content", "content": { "type": "text", "text": "two" } }] })
                ),
                updates(json!({ "sessionUpdate": "tool_call", "toolCallId": "c2" })),
                text("after"),
                updates(
                    json!({ "sessionUpdate": "session_info_update", "_meta": { "kiro": { "contextUsagePercentage": 12.5 } } })
                ),
                updates(json!({ "sessionUpdate": "session_info_update", "title": "t" })),
                tells(
                    "session/update",
                    json!({ "sessionId": "other", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "not mine" } } })
                ),
                permission(json!(5), "sess_1", once.clone()),
                permission(json!("six"), "other", once.clone()),
                permission(
                    json!(7),
                    "sess_1",
                    json!([{ "kind": "allow_always", "optionId": "always" }])
                ),
                permission(json!(8), "sess_1", json!(null)),
                json!([["say", { "id": 9, "method": "_kiro/other", "params": {} }]]),
                json!([["wait", { "id": 9 }], ["wait", { "method": "session/cancel" }]]),
                kiro_ends("cancelled"),
                prompted(),
                text("again"),
                kiro_ends("odd"),
                prompted(),
                refuses("nothing", json!({})),
            ])]),
            joined([
                json!([
                    start(KIRO, json!({ "effort": "high" })),
                    ["until", "uno", "busy"],
                    ["sleep", 400]
                ]),
                looks(),
                json!([
                    ["enqueue", "uno", "no"],
                    ["interrupt", "uno"],
                    ["until", "uno", "idle"]
                ]),
                looks(),
                json!([
                    ["send", "uno", "two"],
                    ["until", "uno", "idle"],
                    ["status", "uno"],
                    ["activity", "uno", 0],
                    ["send", "uno", "three"],
                    ["status", "uno"],
                    ["stop", "uno"],
                    ["status", "uno"]
                ]),
            ]),
        ),
        case(
            "kiro-sets-everything",
            json!([joined([
                kiro_opens(),
                replies(
                    "session/new",
                    json!({ "sessionId": "sess_1", "configOptions": offers("model-a", "low", "off") })
                ),
                kiro_sets("model-b", "low", "off"),
                kiro_sets("model-b", "high", "off"),
                kiro_sets("model-b", "high", "on"),
                prompted(),
                kiro_ends("end_turn"),
            ])]),
            json!([
                start(KIRO, json!({ "effort": "high", "model": "model-b" })),
                ["until", "uno", "idle"],
                ["status", "uno"]
            ]),
        ),
        case(
            "kiro-offers-before",
            json!([joined([
                kiro_opens(),
                json!([["wait", { "method": "session/new" }]]),
                updates(
                    json!({ "sessionUpdate": "config_option_update", "configOptions": offers("model-a", "low", "on") })
                ),
                json!([["say", { "id": "$last.id", "result": { "sessionId": "sess_1" } }]]),
                prompted(),
                kiro_ends("max_tokens"),
            ])]),
            json!([
                start(KIRO, json!({})),
                ["until", "uno", "idle"],
                ["status", "uno"]
            ]),
        ),
        case(
            "kiro-offers-after",
            json!([joined([
                kiro_opens(),
                replies("session/new", json!({ "sessionId": "sess_1" })),
                json!([["sleep", 200]]),
                updates(json!({ "sessionUpdate": "config_option_update", "configOptions": [] })),
                updates(
                    json!({ "sessionUpdate": "config_option_update", "configOptions": offers("model-a", "low", "on") })
                ),
                prompted(),
                refuses("nothing", json!({})),
            ])]),
            json!([
                start(KIRO, json!({})),
                ["until", "uno", "busy"],
                ["status", "uno"]
            ]),
        ),
        case(
            "kiro-offers-nothing",
            json!([joined([
                kiro_opens(),
                replies("session/new", json!({ "sessionId": "sess_1" }))
            ])]),
            failed(KIRO),
        )
        .timing(json!({ "request": 3000 })),
        fails(
            "kiro-without-the-model",
            joined([
                kiro_opens(),
                replies(
                    "session/new",
                    json!({ "sessionId": "sess_1", "configOptions": [{ "id": "model", "options": [{ "value": "other" }] }] }),
                ),
            ]),
        ),
        effort(
            "kiro-without-the-effort",
            joined([
                kiro_opens(),
                replies(
                    "session/new",
                    json!({ "sessionId": "sess_1", "configOptions": [{ "id": "model", "currentValue": "model-a", "options": [{ "value": "model-a" }] }] }),
                ),
            ]),
        ),
        effort(
            "kiro-does-not-take-it",
            joined([kiro_opened(), kiro_sets("model-a", "low", "on")]),
        ),
        effort(
            "kiro-refuses-it",
            joined([
                kiro_opened(),
                refuses(
                    "session/set_config_option",
                    json!({ "code": -32602, "message": "no" }),
                ),
            ]),
        ),
        fails(
            "kiro-without-session",
            joined([kiro_opens(), replies("session/new", json!({}))]),
        ),
        fails(
            "kiro-needs-login",
            joined([
                kiro_opens(),
                refuses("session/new", json!({ "code": -32000, "message": "login" })),
            ]),
        ),
        fails(
            "kiro-needs-login-later",
            joined([
                kiro_opened(),
                prompted(),
                json!([["say", { "id": "$prompt.id", "error": { "code": -32000 } }]]),
            ]),
        ),
        case(
            "kiro-refuses-a-turn",
            json!([joined([
                kiro_opened(),
                prompted(),
                json!([["say", { "id": "$prompt.id", "error": { "code": -32603, "message": "x" } }]])
            ])]),
            json!([
                start(KIRO, json!({})),
                ["until", "uno", "idle"],
                ["status", "uno"]
            ]),
        ),
        fails(
            "kiro-asks-for-something-else",
            joined([
                kiro_opened(),
                prompted(),
                json!([["say", { "id": 3, "method": "fs/read_text_file", "params": {} }]]),
            ]),
        ),
        case(
            "kiro-recovers",
            json!([joined([
                kiro_opens(),
                replies(
                    "session/load",
                    json!({ "configOptions": offers("model-a", "low", "on") })
                )
            ])]),
            json!([
                resumes("sess_1", true),
                ["until", "uno", "idle"],
                ["status", "uno"],
                ["activity", "uno", 0]
            ]),
        ),
        case(
            "kiro-does-not-recover",
            json!([joined([
                kiro_opens(),
                refuses("session/load", json!({ "code": -32000 }))
            ])]),
            json!([
                resumes("sess_1", true),
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "kiro-cannot-load",
            json!([joined([replies(
                "initialize",
                json!({ "agentCapabilities": {} })
            )])]),
            json!([
                resumes("sess_1", false),
                ["failed", "uno"],
                ["status", "uno"]
            ]),
        ),
        case(
            "kiro-of-before",
            json!([joined([
                kiro_opens(),
                replies("session/load", json!({})),
                prompted(),
                tells(
                    "session/update",
                    json!({ "sessionId": old, "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "old" } } })
                ),
                permission(json!(5), old, once),
                json!([["wait", { "id": 5 }], ["say", { "id": "$prompt.id", "error": { "code": -32000 } }]]),
            ])]),
            json!([
                start(KIRO, json!({ "resume_id": old, "effort": "low" })),
                ["until", "uno", "idle"],
                ["status", "uno"],
                ["activity", "uno", 0]
            ]),
        ),
    ]);
}

/// xorshift: the same packets for the same seed.
struct Chance(u64);

impl Chance {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
    fn of<'a, T>(&mut self, all: &'a [T]) -> &'a T {
        &all[self.below(all.len())]
    }
}

/// Changes some field for something that may not belong there.
fn spoiled(value: &mut Value, chance: &mut Chance, others: &[Value]) {
    let inner: Vec<&mut Value> = match value {
        Value::Object(fields) => fields.values_mut().collect(),
        Value::Array(items) => items.iter_mut().collect(),
        _ => Vec::new(),
    };
    if inner.is_empty() || chance.below(4) == 0 {
        *value = chance.of(others).clone();
        return;
    }
    let which = chance.below(inner.len());
    if let Some(inner) = inner.into_iter().nth(which) {
        spoiled(inner, chance, others);
    }
}

/// The program says a hundred packets of these, some of them spoiled.
fn storm(cli: &str, begins: &Value, packets: &[Value], others: &[Value]) {
    let of = |name: &str, usual: u64| {
        let given = std::env::var(name)
            .ok()
            .and_then(|given| given.parse().ok());
        given.unwrap_or(usual)
    };
    let (from, many) = (of("STORM_FROM", 1), of("STORMS", 8));
    let cases = (from..from + many).map(|seed| {
        let mut chance = Chance(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let packets = (0..100).map(|_| {
            let mut packet = chance.of(packets).clone();
            if chance.below(5) == 0 {
                spoiled(&mut packet, &mut chance, others);
            }
            if packet.is_object() {
                json!(["say", packet])
            } else {
                json!(["sleep", 0])
            }
        });
        let steps = joined([begins.clone(), packets.collect()]);
        let orders = joined([json!([start(cli, json!({})), ["done", "uno"]]), looks()]);
        case(&format!("storm-{cli}-{seed}"), json!([steps]), orders)
    });
    check(cases.collect());
}

#[test]
fn whatever_claude_code_says_is_understood_as_in_1_0_3() {
    let session = "$session";
    let own = |fields: Value| {
        let mut packet = fields;
        packet["session_id"] = json!(session);
        packet
    };
    let block = |id: &str, content: Value| {
        own(json!({ "type": "assistant", "message": { "id": id, "content": content } }))
    };
    let delta = |index: u64, text: &str| {
        own(
            json!({ "type": "stream_event", "event": { "type": "content_block_delta", "index": index, "delta": { "type": "text_delta", "text": text } } }),
        )
    };
    let asks = |id: &str| json!({ "type": "control_request", "request_id": id, "request": { "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": { "questions": colours() } } });
    storm(
        CLAUDE,
        &claude_begins(),
        &[
            own(
                json!({ "type": "stream_event", "event": { "type": "message_start", "message": { "id": "m1" } } }),
            ),
            delta(0, "some "),
            delta(0, "words"),
            delta(1, "others"),
            block("m1", json!([{ "type": "text", "text": "some words" }])),
            block(
                "m1",
                json!([{ "type": "tool_use", "name": "Read", "input": { "file_path": "/a", "n": 1.50 } }, { "type": "text", "text": "x" }]),
            ),
            block(
                "m2",
                json!([{ "type": "tool_result", "content": [{ "type": "text", "text": "r" }] }]),
            ),
            own(
                json!({ "type": "user", "uuid": "u1", "message": { "content": [{ "type": "tool_result", "content": "plain" }] } }),
            ),
            asks("q1"),
            asks("q2"),
            json!({ "type": "control_cancel_request", "request_id": "q1" }),
            json!({ "type": "control_cancel_request", "request_id": "q2" }),
            json!({ "type": "control_request", "request_id": "t1", "request": { "subtype": "can_use_tool", "tool_name": "Bash" } }),
            own(json!({ "type": "system", "subtype": "init" })),
            own(json!({ "type": "system", "subtype": "status" })),
            own(json!({ "type": "result", "subtype": "success", "is_error": false, "uuid": "r1" })),
        ],
        &[
            json!(null),
            json!(0),
            json!(""),
            json!("m1"),
            json!([]),
            json!({}),
            json!(true),
            json!("q1"),
            json!("text"),
        ],
    );
}

#[test]
fn whatever_codex_says_is_understood_as_in_1_0_3() {
    let tells = |method: &str, params: Value| json!({ "method": method, "params": params });
    let turn = |method: &str, id: &str, status: &str| {
        tells(
            method,
            json!({ "threadId": "T1", "turn": { "id": id, "status": status } }),
        )
    };
    let item = |method: &str, item: Value| {
        tells(
            method,
            json!({ "threadId": "T1", "turnId": "t1", "item": item }),
        )
    };
    let delta = |method: &str, id: &str, text: &str| {
        tells(
            method,
            json!({ "threadId": "T1", "turnId": "t1", "itemId": id, "delta": text }),
        )
    };
    let asks = |id: Value| json!({ "id": id, "method": "item/tool/requestUserInput", "params": { "threadId": "T1", "turnId": "t1", "questions": [{ "id": "a", "header": "h", "question": "q", "options": null }] } });
    let command = json!({ "id": "i1", "type": "commandExecution", "command": "ls", "aggregatedOutput": "out" });
    let call = json!({ "id": "i3", "type": "mcpToolCall", "server": "s", "tool": "t", "arguments": { "b": 1, "a": [2] }, "result": { "content": [{ "type": "text", "text": "r" }] } });
    storm(
        CODEX,
        &joined([codex_opens(), codex_begins("t1")]),
        &[
            item("item/started", command.clone()),
            item("item/completed", command),
            delta("item/commandExecution/outputDelta", "i1", "ou"),
            delta("item/agentMessage/delta", "i2", "He"),
            delta("item/agentMessage/delta", "i2", "llo"),
            item(
                "item/completed",
                json!({ "id": "i2", "type": "agentMessage", "text": "Hello" }),
            ),
            item("item/started", call.clone()),
            item("item/completed", call),
            item(
                "item/completed",
                json!({ "id": "i4", "type": "fileChange", "changes": [{ "kind": { "type": "add" }, "path": "p", "diff": "d" }] }),
            ),
            item(
                "item/completed",
                json!({ "id": "i5", "type": "webSearch", "query": "q", "action": { "type": "openPage", "url": "u" } }),
            ),
            item(
                "item/completed",
                json!({ "id": "i6", "type": "dynamicToolCall", "tool": "t", "namespace": "n", "arguments": "text", "contentItems": [] }),
            ),
            asks(json!(21)),
            asks(json!("22")),
            tells(
                "serverRequest/resolved",
                json!({ "threadId": "T1", "requestId": 21 }),
            ),
            tells(
                "serverRequest/resolved",
                json!({ "threadId": "T1", "requestId": "22" }),
            ),
            turn("turn/started", "t1", "inProgress"),
            turn("turn/started", "t2", "inProgress"),
            turn("turn/completed", "t2", "completed"),
            tells(
                "error",
                json!({ "threadId": "T1", "willRetry": true, "error": {} }),
            ),
            json!({ "id": 99, "result": {} }),
        ],
        &[
            json!(null),
            json!(0),
            json!(""),
            json!("t1"),
            json!([1]),
            json!({}),
            json!(false),
            json!("i1"),
            json!("other"),
        ],
    );
}

#[test]
fn whatever_kiro_says_is_understood_as_in_1_0_3() {
    let update = |update: Value| json!({ "method": "session/update", "params": { "sessionId": "sess_1", "update": update } });
    let text = |text: &str| {
        update(
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
        )
    };
    let permission = |id: Value| json!({ "id": id, "method": "session/request_permission", "params": { "sessionId": "sess_1", "options": [{ "kind": "allow_once", "optionId": "once" }] } });
    storm(
        KIRO,
        &joined([
            kiro_opened(),
            json!([["wait", { "method": "session/prompt" }]]),
        ]),
        &[
            text("some "),
            text("words"),
            update(
                json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "T", "rawInput": { "z": 1, "a": null } }),
            ),
            update(
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "content": [{ "type": "content", "content": { "type": "text", "text": "r" } }] }),
            ),
            update(
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "failed" }),
            ),
            update(
                json!({ "sessionUpdate": "session_info_update", "_meta": { "kiro": { "a": 1 } } }),
            ),
            update(
                json!({ "sessionUpdate": "config_option_update", "configOptions": offers("model-b", "low", "on") }),
            ),
            permission(json!(31)),
            permission(json!("32")),
            json!({ "id": 33, "method": "_kiro/x" }),
            json!({ "id": 99, "error": { "code": 1 } }),
        ],
        &[
            json!(null),
            json!(0),
            json!(""),
            json!("c1"),
            json!([]),
            json!({}),
            json!(true),
            json!("once"),
            json!("text"),
        ],
    );
}
