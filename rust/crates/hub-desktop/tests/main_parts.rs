//! What `main.ts` does without windows for the person: the language, a stored PDF, the restart of
//! Claude Desktop and whether the window is seen.

#![allow(clippy::unwrap_used)]

mod common;

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::Scratch;
use hub_desktop::clients::{Clients, Platform};
use hub_desktop::command::{Failed, Runner, Spawner};
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::language::Preference;
use hub_desktop::pending_restarts::{PendingRestarts, Question, Shell};
use hub_desktop::session::{Answered, Call, Core};
use hub_desktop::stored_pdf::{self, File, Files};
use hub_desktop::{BoxFuture, Log, visibility};
use serde_json::{Value, json};

const STARTED: f64 = 1_767_182_400_123.5;
const VERSION: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

#[derive(Default)]
struct World {
    trace: Mutex<Vec<Value>>,
    /// The step in course.
    step: Mutex<Value>,
    closed: Mutex<bool>,
}

impl World {
    fn write(&self, entry: Value) {
        self.trace.lock().unwrap().push(entry);
    }

    fn step(&self, name: &str) -> Value {
        self.step.lock().unwrap()[name].clone()
    }

    fn status(&self) -> u16 {
        let status = self.step("answer")["status"].as_u64().unwrap_or(200);
        u16::try_from(status).unwrap()
    }
}

impl Core for World {
    fn call(&self, call: Call) -> BoxFuture<'_, Result<Answered, String>> {
        self.write(json!(["call", call.path]));
        let body = self.step("answer")["body"].to_string();
        let status = self.status();
        Box::pin(async move { Ok(Answered { status, body }) })
    }
}

impl Files for World {
    fn file(&self, path: String) -> BoxFuture<'_, Result<File, String>> {
        self.write(json!(["call", path]));
        let answer = self.step("answer");
        let disposition = answer["headers"]["content-disposition"].as_str();
        let file = File {
            status: self.status(),
            disposition: disposition.map(str::to_owned),
            data: STANDARD.decode(answer["bytes"].as_str().unwrap()).unwrap(),
        };
        Box::pin(async move { Ok(file) })
    }
}

impl Shell for World {
    fn is_available(&self) -> bool {
        true
    }
    fn refresh(&self) {
        self.write(json!(["refresh"]));
    }
    fn offer(&self, title: String, body: String) {
        self.write(json!(["offer", title, body]));
    }
    fn tell(&self, title: String, body: String) {
        self.write(json!(["tell", title, body]));
    }
    fn confirm(&self, asked: Question) -> BoxFuture<'_, bool> {
        self.write(json!([
            "ask",
            asked.message,
            asked.detail,
            asked.accept,
            asked.decline
        ]));
        let accepts = self.step("accepts") == true;
        Box::pin(async move { accepts })
    }
}

struct Tools(Arc<World>);

impl Runner for Tools {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: Vec<OsString>,
    ) -> BoxFuture<'a, Result<String, Failed>> {
        let args: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        self.0.write(json!(["run", command, args]));
        let mut closed = self.0.closed.lock().unwrap();
        *closed |= command == "osascript";
        let running = self.0.step("running") == true && !*closed;
        Box::pin(async move {
            if command == "pgrep" && !running {
                return Err(Failed::default());
            }
            Ok(String::new())
        })
    }
}

impl Spawner for Tools {
    fn spawn(&self, _: &Path, _: &[&str]) -> Result<(), String> {
        Ok(())
    }
}

/// The language as the interface names it.
fn name(texts: &Texts) -> &'static str {
    match texts.language() {
        Language::Es => "es",
        Language::En => "en",
    }
}

async fn run(scenario: &Value) -> Value {
    let world = Arc::new(World::default());
    let texts = Arc::new(Texts::new(Language::Es));
    let text = |name: &str| scenario[name].as_str().unwrap_or_default().to_owned();
    let folder = text("folder");
    let file = text("languageFile");
    let preference = Preference::read(file.clone().into(), text("locale"));
    let platform = match scenario["platform"].as_str() {
        Some("linux") => Platform::Linux,
        _ => Platform::MacOs,
    };
    let tools = Arc::new(Tools(world.clone()));
    let clients = Clients {
        platform,
        local_data: None,
        runner: tools.clone(),
        spawner: tools,
        exists: |_| false,
    };
    let silent = scenario["silent"] == true;
    let restarts = PendingRestarts::new(world.clone(), clients, texts.clone(), silent);
    let log: Log = {
        let world = world.clone();
        Arc::new(move |line| {
            let line = line.split_once(": ").map_or(line, |(line, _)| line);
            world.write(json!(["log", line]));
        })
    };
    for step in scenario["steps"].as_array().unwrap() {
        *world.step.lock().unwrap() = step.clone();
        *world.closed.lock().unwrap() = false;
        match step["do"].as_str().unwrap() {
            "language" => {
                texts.speak(preference.language());
                world.write(json!(["language", preference.chosen(), name(&texts)]));
            }
            "choose" => {
                let value = step["value"].as_str().unwrap();
                let chosen = preference.choose(value, &texts, &log);
                world.write(json!(["chosen", chosen, name(&texts)]));
                world.write(json!(["kept", std::fs::read_to_string(&file).ok()]));
            }
            "pdf" => {
                let refuses = scenario["refuses"].as_str().map(str::to_owned);
                let show = |path: &Path| {
                    world.write(json!(["open", path]));
                    refuses.clone().map_or(Ok(()), Err)
                };
                let id = step["id"].as_str().unwrap();
                let folder = Path::new(&folder);
                let outcome = stored_pdf::open(&*world, id, folder, &texts, &show).await;
                let shown = outcome.ok.then(|| std::fs::read(&outcome.detail).unwrap());
                let shown = shown.map(|data| STANDARD.encode(data));
                let mode = outcome.ok.then(|| mode(Path::new(&outcome.detail)));
                world.write(json!(["pdf", outcome.ok, outcome.detail, shown, mode]));
            }
            "poll" => {
                restarts.poll().await;
                world.write(json!(["polled"]));
            }
            "confirm" => restarts.confirm().await,
            _ => {
                let visible = step["visible"] == true;
                visibility::record(Path::new(&folder), STARTED, visible, 0);
                let told = Path::new(&folder).join("desktop-visibility.json");
                let told = std::fs::read_to_string(told).unwrap();
                let own = format!("\"pid\":{}", std::process::id());
                world.write(json!(["told", told.replace(&own, "\"pid\":7")]));
            }
        }
    }
    let trace = world.trace.lock().unwrap();
    Value::Array(trace.clone())
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode(_: &Path) -> u32 {
    0o666
}

/// Each side with folders of its own, which are named the same in what they did.
async fn compare(scenarios: impl Fn(&Path) -> Vec<Value>) -> Vec<Value> {
    let scratch = Scratch::new();
    let sides = ["ours", "their"].map(|side| {
        let folder = scratch.0.join(side);
        std::fs::create_dir(&folder).unwrap();
        folder
    });
    let ours = scenarios(&sides[0]);
    let theirs = common::over(&scenarios(&sides[1]), "main-reference.mjs");
    let mut done = Vec::new();
    for (ours, theirs) in ours.iter().zip(theirs) {
        let did = run(ours).await;
        let theirs = theirs.to_string().replace("their", "ours");
        assert_eq!(did.to_string(), theirs, "\n{ours}");
        done.push(did);
    }
    done
}

#[tokio::test]
async fn the_language_is_the_one_that_the_person_chose() {
    let scenario = |folder: &Path, at: usize, kept: Option<&str>, locale: &str, values: &[&str]| {
        let file = folder.join(format!("language-{at}"));
        if let Some(kept) = kept {
            std::fs::write(&file, kept).unwrap();
        }
        let mut steps = vec![json!({ "do": "language" })];
        steps.extend(
            values
                .iter()
                .map(|it| json!({ "do": "choose", "value": it })),
        );
        json!({ "folder": folder, "languageFile": file, "locale": locale, "steps": steps })
    };
    let done = compare(|folder| {
        let mut all = vec![
            scenario(folder, 0, None, "en-US", &["es", "auto", "fr", "en", ""]),
            scenario(folder, 1, Some(" en\n"), "es-AR", &["auto"]),
            scenario(folder, 2, Some("de"), "pt-BR", &[]),
            scenario(folder, 3, Some("auto"), "EN_GB", &[]),
            scenario(folder, 4, Some("es"), "en", &[]),
            scenario(folder, 5, None, "", &[]),
            scenario(folder, 6, None, "eng", &[]),
        ];
        let nowhere = folder.join("nowhere").join("language");
        let steps = [json!({ "do": "choose", "value": "en" })];
        all.push(
            json!({ "folder": folder, "languageFile": nowhere, "locale": "", "steps": steps }),
        );
        all
    })
    .await;
    assert_eq!(done[0][0], json!(["language", "auto", "en"]));
    assert_eq!(done[7][0][0], "log");
}

#[tokio::test]
async fn a_stored_pdf_opens_in_the_program_of_the_system() {
    let pdf = STANDARD.encode(b"%PDF-1.7 one");
    let step = |id: &str, status: u16, bytes: &str, disposition: &str| {
        let mut headers = json!({});
        if !disposition.is_empty() {
            headers["content-disposition"] = disposition.into();
        }
        let answer = json!({ "status": status, "bytes": bytes, "headers": headers });
        json!({ "do": "pdf", "id": id, "answer": answer })
    };
    let long = "a".repeat(130);
    let names = [
        "Acta%20de%20reuni%C3%B3n.pdf",
        "CON.pdf",
        "com1.backup.pdf",
        "com10.pdf",
        "lpt%C2%B9.pdf",
        "Nul",
        "a%2Fb%5C..%3C%3E%3A%22%7C%3F%2A%0A%7F.PDF",
        "x.pdf.pdf",
        "punto...%20.pdf",
        ".pdf",
        "%E0%A4%A",
        "%zz.pdf",
        "%",
        "",
        &long,
        "%F0%9F%93%84.pdf",
    ];
    let done = compare(|folder| {
        let folders = |at: usize| {
            let folder = folder.join(at.to_string());
            std::fs::create_dir(&folder).unwrap();
            folder
        };
        let named = names.iter().enumerate().map(|(at, name)| {
            let disposition = format!("attachment; filename*=UTF-8''{name}; other=1");
            let steps = [step(VERSION, 200, &pdf, &disposition)];
            json!({ "folder": folders(at), "steps": steps })
        });
        let mut all: Vec<Value> = named.collect();
        let other = STANDARD.encode(b"%PDF-1.7 other");
        all.push(json!({ "folder": folders(100), "steps": [
            step("../../etc/passwd", 200, &pdf, ""),
            step(&"z".repeat(36), 200, &pdf, ""),
            step(&VERSION.to_uppercase(), 200, &pdf, "attachment; filename=\"x.pdf\""),
            step(VERSION, 404, &pdf, ""),
            step(VERSION, 200, &STANDARD.encode(b"MZ\x90"), ""),
            step(VERSION, 200, &STANDARD.encode(b"%PDF"), ""),
            step(VERSION, 200, &pdf, ""),
            // The same length is the same version; another one is written again.
            step(VERSION, 200, &STANDARD.encode(b"%PDF-1.7 two"), ""),
            step(VERSION, 200, &other, ""),
        ] }));
        all.push(
            json!({ "folder": folders(101), "refuses": "no program", "steps": [
            step(VERSION, 200, &pdf, ""),
        ] }),
        );
        all
    })
    .await;
    let last = done.last().unwrap();
    assert_eq!(last[2], json!(["pdf", false, "no program", null, null]));
}

#[tokio::test(start_paused = true)]
async fn claude_desktop_is_offered_to_start_again() {
    let entry = |snapshot: &str, changes: Value| {
        json!([
            { "agent_id": "c", "cli_kind": "claude_code", "snapshot_hash": "x", "changes": null },
            { "agent_id": "a", "cli_kind": "claude_desktop", "snapshot_hash": snapshot, "changes": changes },
        ])
    };
    let changes = |auto: &[&str]| {
        json!({
            "skills": { "added": ["uno", "dos"], "removed": ["tres"], "changed": [], "auto": auto },
            "servers": { "added": ["github"], "removed": [] },
        })
    };
    let none = json!({
        "skills": { "added": [], "removed": [], "changed": [], "auto": [] },
        "servers": { "added": [], "removed": [] },
    });
    let poll = |body: Value, running: bool| json!({ "do": "poll", "running": running, "answer": { "body": body } });
    let confirm = |accepts: bool, running: bool| json!({ "do": "confirm", "accepts": accepts, "running": running });
    let steps = json!([
        confirm(false, false),
        poll(json!([]), true),
        poll(entry("s1", changes(&["uno"])), true),
        poll(entry("s1", changes(&["uno"])), true),
        poll(entry("s2", changes(&["uno", "dos", "tres"])), true),
        confirm(false, true),
        confirm(true, true),
        { "do": "poll", "answer": { "status": 500, "body": [] } },
        confirm(true, false),
        poll(entry("s3", Value::Null), true),
        confirm(false, true),
        poll(entry("s3", none.clone()), true),
        confirm(false, true),
        poll(json!([]), true),
        // Told again once the previous list was loaded, and only while it runs.
        poll(entry("s4", changes(&["uno"])), true),
        poll(entry("s5", changes(&["uno", "cinco"])), false),
        poll(entry("s5", changes(&["uno", "cinco"])), true),
    ]);
    let done = compare(|folder| {
        let of = |more: Value| {
            let mut scenario = json!({ "folder": folder, "steps": steps });
            let more = more.as_object().unwrap().clone();
            scenario.as_object_mut().unwrap().extend(more);
            scenario
        };
        vec![
            of(json!({})),
            of(json!({ "silent": true })),
            of(json!({ "platform": "linux" })),
        ]
    })
    .await;
    let offers = |trace: &Value| {
        let trace = trace.as_array().unwrap();
        trace.iter().filter(|entry| entry[0] == "offer").count()
    };
    assert_eq!([0, 1, 2].map(|at| offers(&done[at])), [3, 0, 0]);
}

#[tokio::test]
async fn the_hooks_are_told_whether_the_window_is_seen() {
    let steps = json!([{ "do": "seen", "visible": true }, { "do": "seen", "visible": false }]);
    let done = compare(|folder| vec![json!({ "folder": folder, "steps": steps })]).await;
    assert_eq!(done[0].as_array().unwrap().len(), 2);
}
