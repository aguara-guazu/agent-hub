//! The session of Claude Code when it expires, with this crate and with 1.0.3. The program is
//! simulated: the real one is never started. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{difference, environment, fixtures, heard, launcher, plain, prepare};
use hub_fleet::login::{Limits, Listener, Login, Notice, Source, Stopped};
use serde_json::{Value, json};

type Later<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Default)]
struct Notes {
    told: Mutex<Vec<Value>>,
    off: AtomicBool,
}

impl Listener for Notes {
    fn enabled(&self) -> bool {
        !self.off.load(Ordering::SeqCst)
    }
    fn changed(&self) {
        self.told.lock().unwrap().push(json!("changed"));
    }
    fn notify(&self, notice: Notice) -> Later<'_, ()> {
        self.told.lock().unwrap().push(json!({
            "key": notice.key,
            "state": if notice.restored { "restored" } else { "required" },
            "team_id": notice.team,
            "observed_at": notice.observed_at,
            "members": notice.members,
        }));
        Box::pin(async {})
    }
    fn restored(&self) -> Later<'_, ()> {
        self.told.lock().unwrap().push(json!("restored"));
        Box::pin(async {})
    }
}

async fn run(login: &Login, notes: &Notes, order: &Value, log: &Path) -> Value {
    let text = |at: usize| order[at].as_str().unwrap().to_owned();
    let nap = |time| tokio::time::sleep(Duration::from_millis(time));
    match order[0].as_str().unwrap() {
        "require" => {
            let (member_id, team_id, name) = (text(1), text(2), text(3));
            let agent = Stopped {
                member_id,
                team_id,
                name,
            };
            login.required_by(agent).await;
        }
        "processing" => login.required_by_processing(),
        "assistant" => login.required_by_assistant(),
        "works" => {
            let source = match text(1).as_str() {
                "agents" => Source::Agents,
                "processing" => Source::Processing,
                _ => Source::Assistant,
            };
            login.works(source).await;
        }
        "refresh" => login.refresh().await,
        "start" => return json!(login.start()),
        "cancel" => return json!(login.cancel()),
        "code" => return login.code(&text(1)).into(),
        "suspend" => login.suspend(),
        "enabled" => notes.off.store(order[1] == false, Ordering::SeqCst),
        "sleep" => nap(order[1].as_u64().unwrap()).await,
        "until" => {
            while json!(login.view().state) != order[1] {
                nap(5).await;
            }
        }
        "launched" => {
            let many = order[1].as_u64().unwrap() as usize;
            let started = || fs::read_to_string(log).unwrap_or_default();
            while started().matches("\"started\"").count() < many {
                nap(5).await;
            }
        }
        "view" => return json!(login.view()),
        name => panic!("unknown order {name}"),
    }
    Value::Null
}

async fn compared(
    name: &str,
    steps: Value,
    orders: Value,
    timing: Value,
    base: PathBuf,
) -> Option<String> {
    let folder = base.join(name);
    prepare(&folder);
    fs::write(folder.join("steps.json"), steps.to_string()).unwrap();
    let text = json!({ "orders": orders, "timing": timing }).to_string();
    fs::write(folder.join("orders.json"), text).unwrap();
    for side in ["ours", "theirs"] {
        fs::write(folder.join(format!("{side}.log")), "").unwrap();
    }
    let mut reference = tokio::process::Command::new("node");
    reference
        .arg(fixtures().join("login-reference.mjs"))
        .arg(&folder)
        .arg(env!("AGENTHUB_REFERENCE"))
        .env_clear()
        .envs(environment(&folder, "theirs"));
    let reference = tokio::spawn(async move { reference.output().await.unwrap() });

    let notes = Arc::new(Notes::default());
    let of = |name: &str| Duration::from_millis(timing[name].as_u64().unwrap_or(20_000));
    let limits = Limits {
        login: of("login"),
        look: of("look"),
    };
    let given = environment(&folder, "ours");
    let login = Login::new(
        launcher(),
        given,
        folder.join("work"),
        limits,
        notes.clone(),
    );
    let mut answers = Vec::new();
    for order in orders.as_array().unwrap() {
        let log = folder.join("ours.log");
        let answer = run(&login, &notes, order, &log);
        let answer = tokio::time::timeout(Duration::from_secs(60), answer).await;
        answers.push(answer.unwrap_or_else(|_| panic!("{name}: {order} never ends")));
    }
    login.suspend();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let ours = json!({
        "answers": answers,
        "told": *notes.told.lock().unwrap(),
        "heard": heard(&folder, "ours"),
    });
    let reference = reference.await.unwrap();
    let error = String::from_utf8_lossy(&reference.stderr);
    assert!(reference.status.success(), "{name}: {error}");
    let theirs = fs::read_to_string(folder.join("theirs.json")).unwrap();
    let mut theirs: Value = serde_json::from_str(&theirs).unwrap();
    theirs["heard"] = heard(&folder, "theirs");
    let different = difference(&plain(&ours), &plain(&theirs), "");
    different.map(|different| format!("{name}: {different}"))
}

fn says(answer: &str) -> Value {
    json!([["raw", answer], ["sleep", 20], ["exit", 0]])
}

#[test]
fn a_session_that_expires_begins_again_as_in_1_0_3() {
    let (out, back) = (
        says("{\"loggedIn\":false}"),
        says("{\"loggedIn\":true,\"email\":\"a@b\"}\n"),
    );
    let ana = json!(["require", "m1", "t2", "Ana"]);
    let beto = json!(["require", "m2", "t1", "Beto"]);
    let eva = json!(["require", "m3", "t2", "Eva"]);
    let signs = json!([
        ["raw", "Open https://example.test/?secret=1\n"],
        ["warn", "waiting"],
        ["sleep", 50],
        ["exit", 0]
    ]);
    let waits = json!([["sleep", 1]]);
    let first = json!(["launched", 1]);
    let cases: Vec<(&str, Value, Value, Value)> = vec![
        (
            "signs-in",
            json!([out, signs, back]),
            json!([
                ["view"],
                ["start"],
                ana,
                beto,
                eva,
                ["require", "m1", "t2", "Ana again"],
                ["processing"],
                first,
                ["view"],
                ["start"],
                ["start"],
                ["works", "agents"],
                ["until", "ok"],
                ["sleep", 100],
                ["view"],
                ["cancel"],
                ["code", "x"]
            ]),
            json!({}),
        ),
        (
            "does-not-sign-in",
            json!([out, [["exit", 1]], out, signs, says("not json")]),
            json!([
                ana,
                first,
                ["sleep", 300],
                ["start"],
                ["until", "failed"],
                ["view"],
                ["start"],
                ["until", "failed"],
                ["view"]
            ]),
            json!({}),
        ),
        (
            "cancelled",
            json!([out, waits, out]),
            json!([
                ["assistant"],
                first,
                ["sleep", 300],
                ["start"],
                ["launched", 2],
                ["sleep", 200],
                ["code", "1234#ab"],
                ["sleep", 100],
                ["cancel"],
                ["cancel"],
                ["until", "cancelled"],
                ["view"],
                ["code", "no"]
            ]),
            json!({}),
        ),
        (
            "cancelled-when-it-was-in",
            json!([out, waits, back]),
            json!([
                ana,
                first,
                ["sleep", 300],
                ["start"],
                ["launched", 2],
                ["sleep", 200],
                ["cancel"],
                ["until", "ok"],
                ["sleep", 100],
                ["view"]
            ]),
            json!({}),
        ),
        (
            "cancelled-without-believing-it",
            json!([back, waits]),
            json!([
                ana,
                first,
                ["sleep", 300],
                ["start"],
                ["launched", 2],
                ["sleep", 200],
                ["cancel"],
                ["until", "cancelled"],
                ["view"]
            ]),
            json!({}),
        ),
        (
            "takes-too-long",
            json!([out, waits, out]),
            json!([
                ana,
                first,
                ["sleep", 300],
                ["start"],
                ["until", "expired"],
                ["view"]
            ]),
            json!({ "login": 1500 }),
        ),
        (
            "outside",
            json!([out, back]),
            json!([ana, beto, first, ["refresh"], ["view"], ["refresh"]]),
            json!({}),
        ),
        (
            "outside-without-believing-it",
            json!([back]),
            json!([ana, first, ["refresh"], ["view"]]),
            json!({}),
        ),
        (
            "no-answer",
            json!([waits]),
            json!([ana, first, ["refresh"], ["view"]]),
            json!({ "look": 10_000 }),
        ),
        (
            "goes-on",
            json!([out]),
            json!([
                ana,
                beto,
                ["processing"],
                ["assistant"],
                first,
                ["sleep", 300],
                ["works", "agents"],
                ["works", "agents"],
                ["view"],
                ana,
                ["view"],
                ["works", "processing"],
                ["works", "assistant"],
                ["view"],
                ["works", "agents"],
                ["view"],
                ["works", "agents"],
            ]),
            json!({}),
        ),
        (
            "off",
            json!([out, waits, out]),
            json!([
                ["enabled", false],
                ana,
                ["processing"],
                ["assistant"],
                ["view"],
                ["enabled", true],
                ana,
                first,
                ["sleep", 300],
                ["enabled", false],
                ["start"],
                ["enabled", true],
                ["start"],
                ["launched", 2],
                ["sleep", 200],
                ["suspend"],
                ["view"],
                ["sleep", 500],
                beto,
                ["launched", 3],
                ["view"],
            ]),
            json!({}),
        ),
    ];
    let base = std::env::temp_dir().join(format!("hub-fleet-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&base).unwrap();
    let base = hub_js::path::realpath_promises(&base).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let different: Vec<String> = runtime.block_on(async {
        let turns = Arc::new(tokio::sync::Semaphore::new(if cfg!(windows) {
            2
        } else {
            5
        }));
        let running = cases.into_iter().map(|(name, steps, orders, timing)| {
            let (turns, base) = (turns.clone(), base.clone());
            tokio::spawn(async move {
                let _turn = turns.acquire().await.unwrap();
                compared(name, steps, orders, timing, base).await
            })
        });
        let mut different = Vec::new();
        for case in running.collect::<Vec<_>>() {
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
    fs::remove_dir_all(&base).unwrap();
}
