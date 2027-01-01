//! The recordings of the desktop against the ones of 1.0.3, each in its folder and under a clock that
//! only moves when told.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::any::Any;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::Scratch;
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::modules::transcriptions::{
    Capture, Click, Decide, Decision, Ear, Parts, Question, Recordings, Source, Studio, Told,
    Track, View,
};
use hub_desktop::modules::{Host, Notice};
use hub_desktop::session::{Answered, Call, Core};
use hub_desktop::{BoxFuture, Clock};
use hub_store::locks;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

fn start_of_time() -> i64 {
    hub_js::parse_date("2026-12-30T12:00:00.000Z").unwrap()
}

/// The core and the system, which write down what is asked of them.
struct World {
    began: Instant,
    trace: Mutex<Vec<Value>>,
    answers: Mutex<HashMap<String, Vec<Value>>>,
    state: Mutex<HashMap<String, Value>>,
    ear: Mutex<Option<Ear>>,
    decide: Mutex<Option<Decide>>,
    /// Whether the window of the last question broke.
    broken: Mutex<Arc<Mutex<bool>>>,
    live: Mutex<Vec<Click>>,
    status: Mutex<Value>,
    /// The others were already heard in this recording.
    is_readable: Mutex<bool>,
    held: Mutex<HashMap<String, locks::ExclusiveLock>>,
}

impl World {
    fn write(&self, entry: Vec<Value>) {
        let gone = u64::try_from(self.began.elapsed().as_millis()).unwrap();
        let entry = [vec![gone.into()], entry].concat();
        self.trace.lock().unwrap().push(entry.into());
    }

    fn is(&self, what: &str) -> bool {
        self.state.lock().unwrap().get(what) != Some(&json!(false))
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

struct Fake(Arc<World>);

struct Recorder(Arc<World>);

impl Capture for Recorder {
    fn start(&self) {
        self.0.write(vec!["capture".into(), "start".into()]);
    }
    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        self.0.write(vec!["capture".into(), "stop".into()]);
        Box::pin(async {
            if self.0.is("stops") {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(8)).await;
            Err("timeout".to_owned())
        })
    }
    fn close(&self) {
        self.0.write(vec!["capture".into(), "close".into()]);
    }
    fn read_names(&self, _: Source) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("no permission".to_owned()) })
    }
}

struct Asked(Arc<World>, Arc<Mutex<bool>>);

impl Question for Asked {
    fn is_closed(&self) -> bool {
        *self.1.lock().unwrap()
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        if !self.is_closed() {
            self.0.write(vec!["unask".into()]);
        }
    }
}

impl Core for Fake {
    fn call(&self, call: Call) -> BoxFuture<'_, Result<Answered, String>> {
        let body = call.body.map(|body| serde_json::from_str(&body).unwrap());
        let body: Value = body.unwrap_or_default();
        let method = call.method.as_str();
        let entry = ["call", method, &call.path].map(Value::from);
        self.0.write([entry.to_vec(), vec![body.clone()]].concat());
        let answer = self.0.next(&call.path);
        Box::pin(async move {
            // The answers come after all that is asked at once, and in its order: each turn that is
            // given up inverts it.
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            tokio::task::spawn_blocking(|| {}).await.unwrap();
            if let Some(delay) = answer.get("delay") {
                tokio::time::sleep(Duration::from_millis(delay.as_u64().unwrap())).await;
            }
            if answer.get("removes").is_some() {
                fs::remove_dir_all(body["directory"].as_str().unwrap()).unwrap();
            }
            if answer.get("error").is_some() {
                return Err("no core".to_owned());
            }
            let status = answer.get("status").map_or(200, |it| it.as_u64().unwrap());
            let raw = answer
                .get("raw")
                .map(|raw| raw.as_str().unwrap().to_owned());
            Ok(Answered {
                status: u16::try_from(status).unwrap(),
                body: raw.unwrap_or_else(|| answer["body"].to_string()),
            })
        })
    }
}

impl Host for Fake {
    fn is_available(&self) -> bool {
        self.0.is("core") && !self.is_leaving()
    }
    fn show(&self, _: Notice) -> bool {
        false
    }
}

impl Studio for Fake {
    fn is_leaving(&self) -> bool {
        self.0.state.lock().unwrap().get("leaving") == Some(&json!(true))
    }

    fn microphone_allowed(&self) -> BoxFuture<'_, bool> {
        let status = self.0.state.lock().unwrap().get("microphone").cloned();
        Box::pin(async move {
            match status.as_ref().map_or("granted", |it| it.as_str().unwrap()) {
                "granted" => true,
                "not-determined" => {
                    self.0.write(vec!["microphone".into()]);
                    self.0.is("accepts")
                }
                _ => false,
            }
        })
    }

    fn capture(&self, ear: Ear) -> BoxFuture<'_, Result<Arc<dyn Capture>, String>> {
        *self.0.ear.lock().unwrap() = Some(ear);
        *self.0.is_readable.lock().unwrap() = false;
        let recorder = Arc::new(Recorder(self.0.clone()));
        Box::pin(async move {
            let after = self.0.state.lock().unwrap().get("opens_after").cloned();
            if let Some(after) = after.and_then(|after| after.as_u64()) {
                tokio::time::sleep(Duration::from_millis(after)).await;
            }
            if self.0.is("opens") {
                return Ok(recorder as Arc<dyn Capture>);
            }
            recorder.close();
            Err("broken".to_owned())
        })
    }

    fn tell(&self, told: Told) {
        self.0.live.lock().unwrap().push(told.click);
        self.0
            .write(vec!["tell".into(), told.title.into(), told.body.into()]);
    }

    fn untell(&self) {
        for _ in self.0.live.lock().unwrap().drain(..) {
            self.0.write(vec!["untell".into()]);
        }
    }

    fn ask(
        &self,
        title: String,
        body: String,
        decide: Decide,
    ) -> Result<Box<dyn Question>, String> {
        if !self.0.is("asks") {
            return Err("no window".to_owned());
        }
        self.0.write(vec!["ask".into(), title.into(), body.into()]);
        *self.0.decide.lock().unwrap() = Some(decide);
        let broken = Arc::new(Mutex::new(false));
        *self.0.broken.lock().unwrap() = broken.clone();
        Ok(Box::new(Asked(self.0.clone(), broken)))
    }

    fn changed(&self, view: &View) {
        let status = serde_json::to_value(&view.status).unwrap();
        let mut last = self.0.status.lock().unwrap();
        if *last != status {
            self.0.write(vec!["status".into(), status.clone()]);
            *last = status;
        }
    }
}

/// Until nothing is read or written. There is one thread for that, so what is asked last ends last.
async fn settle() {
    for _ in 0..25 {
        for _ in 0..30 {
            tokio::task::yield_now().await;
        }
        tokio::task::spawn_blocking(|| {}).await.unwrap();
    }
}

fn language(name: Option<&Value>) -> Language {
    match name.and_then(Value::as_str) {
        Some("en") => Language::En,
        _ => Language::Es,
    }
}

fn read(folder: &Path, start: &Path, found: &mut Map<String, Value>) {
    for entry in fs::read_dir(folder).into_iter().flatten() {
        let path = entry.unwrap().path();
        let name = path.strip_prefix(start).unwrap().to_str().unwrap();
        let name = name.replace('\\', "/");
        if path.is_dir() {
            read(&path, start, found);
            found.insert(name, Value::Null);
            continue;
        }
        if name.starts_with(".backup-pause-") {
            found.insert(name, "asked".into());
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let is_json = name.ends_with(".json") || name.contains("backup-paused-");
        let parsed = is_json.then(|| serde_json::from_str(&text).ok()).flatten();
        found.insert(name, parsed.unwrap_or_else(|| text.into()));
    }
}

/// A file or a folder whose times can be changed.
fn changeable(path: &Path) -> fs::File {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // `FILE_WRITE_ATTRIBUTES` and `FILE_FLAG_BACKUP_SEMANTICS`, which folders need.
        options.access_mode(0x100).custom_flags(0x0200_0000);
    }
    options.open(path).unwrap()
}

struct Stage {
    world: Arc<World>,
    own: Recordings,
    texts: Arc<Texts>,
    folder: std::path::PathBuf,
    source: Option<String>,
    tray: Option<Value>,
}

impl Stage {
    fn new(scenario: &Value, folder: &Path) -> Self {
        let world = Arc::new(World {
            began: Instant::now(),
            trace: Mutex::default(),
            answers: Mutex::new(serde_json::from_value(scenario["answers"].clone()).unwrap()),
            state: Mutex::default(),
            ear: Mutex::default(),
            decide: Mutex::default(),
            broken: Mutex::default(),
            live: Mutex::default(),
            status: Mutex::default(),
            is_readable: Mutex::default(),
            held: Mutex::default(),
        });
        fs::create_dir_all(folder.join("memory")).unwrap();
        let texts = Arc::new(Texts::new(language(scenario.get("language"))));
        let began = world.began;
        let now: Clock =
            Arc::new(move || start_of_time() + i64::try_from(began.elapsed().as_millis()).unwrap());
        let awake = world.clone();
        let own = Recordings::new(Parts {
            host: Arc::new(Fake(world.clone())),
            texts: texts.clone(),
            blocker: Arc::new(move || {
                awake.write(vec!["awake".into(), true.into()]);
                Box::new(Awake(awake.clone())) as Box<dyn Any + Send>
            }),
            now,
            log: Arc::new(|_: &str| {}),
            version: "9.9.9".to_owned(),
            folder: folder.join("recordings"),
            memory: folder.join("memory"),
        });
        Self {
            world,
            own,
            texts,
            folder: folder.to_owned(),
            source: None,
            tray: None,
        }
    }

    /// The recording that did not end, whose folder is the only one without an end.
    fn current(&self) -> String {
        let mut found = Map::new();
        let recordings = self.folder.join("recordings");
        read(&recordings, &recordings, &mut found);
        let current = found.iter().find(|(name, meta)| {
            name.ends_with("/meta.json") && meta.get("ended_at") == Some(&Value::Null)
        });
        current.unwrap().0.split('/').next().unwrap().to_owned()
    }

    async fn step(&mut self, step: &[Value]) {
        let has_id = step
            .iter()
            .any(|it| it.as_str().is_some_and(|it| it.contains("@id")));
        let id = if has_id {
            self.current()
        } else {
            String::new()
        };
        let step: Vec<Value> = step
            .iter()
            .map(|value| match value {
                Value::String(text) => text.replace("@id", &id).into(),
                other => other.clone(),
            })
            .collect();
        let text = |at: usize| step[at].as_str().unwrap().to_owned();
        let track = |at: usize| {
            if step[at] == "mic" {
                Track::Mic
            } else {
                Track::System
            }
        };
        let world = self.world.clone();
        let own = self.own.clone();
        let ear = || world.ear.lock().unwrap().clone().unwrap();
        let at = |at: usize| {
            #[allow(clippy::cast_precision_loss)]
            let start = start_of_time() as f64;
            start + step[at].as_f64().unwrap()
        };
        match step[0].as_str().unwrap() {
            "advance" => {
                let millis = |at: usize| step[at].as_u64().unwrap();
                for _ in 0..millis(1).div_ceil(millis(2)) {
                    tokio::time::advance(Duration::from_millis(millis(2))).await;
                    settle().await;
                }
            }
            "answer" => {
                let queue = serde_json::from_value(step[2].clone()).unwrap();
                world.answers.lock().unwrap().insert(text(1), queue);
            }
            "set" => {
                world.state.lock().unwrap().insert(text(1), step[2].clone());
            }
            "language" => self.texts.speak(language(step.get(1))),
            "start" => own.start(),
            "leave" => {
                tokio::spawn(async move { own.leave().await });
            }
            "wake" => own.woke(step[1] == true),
            "tray" => {
                let action = text(1);
                tokio::spawn(async move {
                    match action.as_str() {
                        "recording-start" => own.record().await,
                        "recording-window" => own.read_names(Source::Window).await,
                        "recording-tab" => own.read_names(Source::Tab).await,
                        _ => drop(own.stop().await),
                    }
                });
            }
            "ipc" => {
                tokio::spawn(async move { answer(&world, &own, &step).await });
            }
            "began" => ear().began(track(1), at(2)),
            "failed" => ear().failed(track(1), text(2)),
            // Only of this side: 1.0.3 reads the names inside its own window.
            "named" => ear().name(at(1), text(2)),
            // Only of this side: a track that opens with its first piece already waiting.
            "heard" => {
                ear().began(track(1), at(2));
                ear().audio(track(1), text(3).into_bytes());
            }
            "audio" => ear().audio(track(1), text(2).into_bytes()),
            "levels" => {
                let level = |name: &str| step[1].get(name).and_then(Value::as_f64);
                ear().levels(level("mic"), level("system"));
                let mut is_readable = world.is_readable.lock().unwrap();
                if level("system").is_some_and(|level| level > 0.003) && !*is_readable {
                    *is_readable = true;
                    ear().readable();
                }
            }
            "unreadable" => ear().unreadable(),
            "question" => {
                let is_stop = step[1] == "stop";
                let decision = if is_stop {
                    Decision::Stop
                } else {
                    Decision::Continue
                };
                world.decide.lock().unwrap().as_ref().unwrap()(decision);
            }
            "broken" => {
                *world.broken.lock().unwrap().lock().unwrap() = true;
                world.write(vec!["unask".into()]);
            }
            "click" => match world.live.lock().unwrap().last().unwrap().clone() {
                Click::Home => world.write(vec!["open".into(), "/home".into()]),
                Click::Source(id) => {
                    self.source = Some(id);
                    world.write(vec!["menu".into()]);
                }
                Click::Nothing => {}
            },
            "source" => {
                let source = if step[1] == 0 {
                    Source::Tab
                } else {
                    Source::Window
                };
                let id = self.source.clone().unwrap();
                tokio::spawn(async move { own.read_names_of(&id, source).await });
            }
            "files" => {
                let mut found = Map::new();
                let recordings = self.folder.join("recordings");
                read(&recordings, &recordings, &mut found);
                world.write(vec!["files".into(), found.into()]);
            }
            "write" => {
                let path = self.folder.join(text(1));
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text(2)).unwrap();
            }
            "remove" => {
                let path = self.folder.join(text(1));
                if path.is_dir() {
                    fs::remove_dir_all(path).unwrap();
                } else {
                    fs::remove_file(path).unwrap();
                }
            }
            "touch" => {
                let at = Duration::from_secs_f64(at(2) / 1000.0);
                let times = fs::FileTimes::new().set_modified(UNIX_EPOCH + at);
                changeable(&self.folder.join(text(1)))
                    .set_times(times)
                    .unwrap();
            }
            "pause" => self.pause(&text(1), step.get(2)),
            // Who took the copy died: its lock stays there and nobody holds it.
            "abandon" => {
                let locks = self.folder.join("memory/backups");
                let lock = locks.join(format!(".capture-{}.lock", text(1)));
                fs::hard_link(&lock, locks.join("kept")).unwrap();
                world.held.lock().unwrap().remove(&text(1)).unwrap();
                fs::rename(locks.join("kept"), lock).unwrap();
            }
            "unpause" => {
                world.held.lock().unwrap().remove(&text(1)).unwrap();
            }
            // What the other side opens for real needs a moment of real time.
            "wait" => {}
            other => panic!("{other}"),
        }
        settle().await;
        let tray = self.own.view().tray;
        let tray = tray.map(|tray| json!({ "title": tray.title, "busy": tray.busy }));
        let tray = Some(tray.unwrap_or_default());
        if self.tray != tray {
            self.world.write(vec!["tray".into(), tray.clone().unwrap()]);
            self.tray = tray;
        }
    }

    /// A copy of the data that asks the recordings to stay still.
    fn pause(&self, generation: &str, change: Option<&Value>) {
        let path = self
            .folder
            .join(format!("memory/backups/.capture-{generation}.lock"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let held = locks::acquire_file_lock(&path, locks::LockOptions::default()).unwrap();
        let identity = locks::lock_file_identity(&path).unwrap().unwrap();
        let owner = locks::lock_owner(&path).unwrap();
        let mut marker = json!({
            "pid": 1, "generation": generation, "at": "x", "lock": identity.path,
            "lock_identity": { "path": identity.path, "dev": identity.dev, "ino": identity.ino },
            "owner": { "pid": owner.pid, "started": owner.started, "token": owner.token },
        });
        for (name, value) in change.and_then(Value::as_object).into_iter().flatten() {
            marker[name] = value.clone();
        }
        let recordings = self.folder.join("recordings");
        fs::create_dir_all(&recordings).unwrap();
        let marker_file = recordings.join(format!(".backup-pause-{generation}"));
        fs::write(marker_file, marker.to_string()).unwrap();
        self.world
            .held
            .lock()
            .unwrap()
            .insert(generation.to_owned(), held);
    }
}

struct Awake(Arc<World>);

impl Drop for Awake {
    fn drop(&mut self) {
        self.0.write(vec!["awake".into(), false.into()]);
    }
}

/// What the interface asks for.
async fn answer(world: &World, own: &Recordings, step: &[Value]) {
    let text = |at: usize| step[at].as_str();
    let status = match step[1].as_str().unwrap() {
        "recordingEnabled" => match own.enable(step[2] == true).await {
            Ok(()) => None,
            Err(_) => return world.write(vec!["answered".into(), step[1].clone(), "error".into()]),
        },
        "recordingStatus" => Some(own.status().await),
        "recordingStart" => Some(own.record_offer(text(2).unwrap()).await),
        "recordingCalendar" => Some(own.choose_calendar(text(2).unwrap(), text(3))),
        "recordingStop" => Some(own.stop().await),
        "recordingDismiss" => Some(own.dismiss(text(2).unwrap())),
        other => panic!("{other}"),
    };
    let status = serde_json::to_value(status).unwrap();
    world.write(vec!["answered".into(), step[1].clone(), status]);
}

async fn run(scenario: &Value, folder: &Path) -> Vec<Value> {
    let mut stage = Stage::new(scenario, folder);
    for step in scenario["steps"].as_array().unwrap() {
        stage.step(step.as_array().unwrap()).await;
    }
    std::mem::take(&mut *stage.world.trace.lock().unwrap())
}

/// Only macOS moves the creation of a file back with its last change. Elsewhere what a recording
/// takes from it is the time of the test and not the one of the scenario.
fn without_creation(value: &mut Value, since: &str) {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| without_creation(item, since)),
        Value::Object(fields) => {
            let began = fields.get("started_at").and_then(Value::as_str);
            if began.is_some_and(|began| began > since) {
                fields["started_at"] = json!("CREATED");
                let title = fields.get("title").and_then(Value::as_str);
                if title.is_some_and(|title| title.starts_with("Reunión del ")) {
                    fields["title"] = json!("CREATED");
                }
            }
            fields
                .values_mut()
                .for_each(|field| without_creation(field, since));
        }
        _ => {}
    }
}

/// What happens at the same moment has no order; the names of the folder and of the recordings are
/// others each time.
fn in_order(trace: &[Value], folder: &Path, scenario: &str) -> Vec<String> {
    let mut text = Value::Array(trace.to_vec());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let since = i64::try_from(now.as_millis()).unwrap() - 30 * 60_000;
    without_creation(&mut text, &hub_js::iso_string(since).unwrap());
    let mut text = common::canonical(&text);
    let folder = json!(folder).to_string();
    text = text.replace(folder.trim_matches('"'), "FOLDER");
    let mut ids: Vec<String> = Vec::new();
    for at in 0..text.len().saturating_sub(36) {
        let Some(part) = text.get(at..at + 36) else {
            continue;
        };
        let is_known = ids.iter().any(|id| id == part) || scenario.contains(part);
        if !is_known && part.as_bytes()[14] == b'4' && uuid::Uuid::try_parse(part).is_ok() {
            ids.push(part.to_owned());
        }
    }
    for (at, id) in ids.iter().enumerate() {
        text = text.replace(id, &format!("ID{at}"));
    }
    let trace: Vec<Value> = serde_json::from_str(&text).unwrap();
    let mut lines: Vec<(u64, String)> = trace
        .iter()
        .map(|entry| (entry[0].as_u64().unwrap(), entry.to_string()))
        .collect();
    lines.sort();
    lines.into_iter().map(|(_, line)| line).collect()
}

fn settings(is_enabled: bool) -> Value {
    json!([{ "body": { "enabled": is_enabled } }])
}

fn upcoming(events: &Value) -> Value {
    json!([{ "body": { "settings": { "enabled": true }, "events": events } }])
}

/// The core that takes each recording, with these meetings.
fn answers(events: &Value) -> Value {
    json!({
        "/api/memory/recordings/settings": settings(true),
        "/api/memory/recordings/upcoming": upcoming(events),
        "/api/memory/recordings": [{ "body": {}, "removes": true }],
    })
}

fn meeting(id: &str, title: &str, start: &str, end: &str) -> Value {
    json!({
        "key": format!("{id}:{start}"), "event_id": id, "title": title,
        "start": format!("2026-12-30T{start}:00.000Z"), "end": format!("2026-12-30T{end}:00.000Z"),
        "platform": "Meet", "attendees": [{ "name": "Ana", "email": "a@example.invalid" }],
    })
}

/// The two tracks open and the first piece of each.
fn opened() -> Vec<Value> {
    let steps = json!([
        ["start"],
        ["tray", "recording-start"],
        ["began", "mic", 100],
        ["began", "system", 200],
        ["audio", "mic", "uno"],
        ["audio", "system", "dos"],
    ]);
    steps.as_array().unwrap().clone()
}

fn with(before: Vec<Value>, steps: Value) -> Value {
    let Value::Array(steps) = steps else { panic!() };
    [before, steps].concat().into()
}

fn scenarios() -> Vec<(&'static str, Value)> {
    let none = json!([]);
    let soon = meeting("e1", "Semanal", "12:05", "12:30");
    let long = meeting("e1", "Semanal <&> larga", "11:55", "12:20");
    let other = meeting("e2", "Otra", "11:50", "12:40");
    let mut invited = soon.clone();
    invited["attendees"] =
        json!([{ "self": true }, { "name": "Ana" }, { "self": false }, { "self": false }]);
    let mut endless = meeting("e3", "Sin fin", "12:05", "12:30");
    endless.as_object_mut().unwrap().remove("end");
    endless.as_object_mut().unwrap().remove("platform");
    let moved = meeting("e1", "Semanal <&> larga", "11:55", "12:30");
    let beside = meeting("e5", "Al lado", "12:05", "12:40");
    let over = meeting("e4", "Terminada", "11:30", "11:55");
    let mut listed = long.clone();
    listed["connector_id"] = json!("c1");
    listed["calendar"] = json!("propio");
    // The calendar that was read well, without the meeting.
    let read_from = |calendar: &str| {
        let read = json!([{ "connector_id": "c1", "calendar": calendar }]);
        json!([{ "body": { "settings": { "enabled": true }, "events": [], "verifiedCalendars": read } }])
    };
    let old = "11111111-1111-4111-8111-111111111111";
    let cut = "22222222-2222-4222-8222-222222222222";
    let empty = "33333333-3333-4333-8333-333333333333";
    let meta = |id: &str, more: &Value| {
        let mut meta = json!({
            "schema": 1, "id": id, "title": "Vieja", "event_id": null, "scheduled_end": null,
            "started_at": "2026-12-30T11:56:00.000Z", "ended_at": "2026-12-30T11:58:00.000Z",
            "tracks": { "mic": { "file": "mic.webm", "started_at": "2026-12-30T11:56:00.000Z", "bytes": 3 } },
            "app_version": "1.0.0", "incomplete": false,
        });
        for (name, value) in more.as_object().unwrap() {
            meta[name] = value.clone();
        }
        meta.to_string()
    };
    vec![
        (
            "both tracks",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["files"], ["audio", "mic", " y más"], ["advance", 30000, 5000], ["files"],
            ["tray", "recording-stop"], ["files"], ["advance", 60000, 15000], ["leave"],
        ])) }),
        ),
        (
            "in English",
            json!({ "language": "en", "answers": answers(&json!([soon])), "steps": with(opened(), json!([
            ["failed", "mic", "gone"], ["advance", 300000, 15000], ["tray", "recording-stop"],
        ])) }),
        ),
        (
            "turned on and off",
            json!({ "answers": answers(&json!([long])), "steps": [
            ["answer", "/api/memory/recordings/settings", settings(false)],
            ["start"], ["ipc", "recordingStatus"], ["tray", "recording-start"],
            ["ipc", "recordingEnabled", true], ["advance", 20000, 5000],
            ["answer", "/api/memory/recordings/settings", settings(true)],
            ["ipc", "recordingEnabled", true], ["advance", 20000, 5000],
            ["ipc", "recordingStart", "e1:11:55"], ["began", "mic", 100], ["audio", "mic", "uno"],
            ["answer", "/api/memory/recordings/settings", settings(false)],
            ["ipc", "recordingEnabled", false], ["ipc", "recordingStatus"], ["files"],
        ] }),
        ),
        (
            "the module turned off while recording, and on again",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["answer", "/api/memory/recordings/settings", settings(false)],
            ["answer", "/api/memory/recordings/upcoming", [{ "body": { "settings": { "enabled": false }, "events": [] } }]],
            ["advance", 60000, 15000], ["ipc", "recordingStatus"], ["files"], ["tray", "recording-start"],
            ["answer", "/api/memory/recordings/settings", settings(true)],
            ["answer", "/api/memory/recordings/upcoming", upcoming(&none)],
            ["advance", 60000, 15000], ["ipc", "recordingStatus"], ["tray", "recording-start"],
            ["began", "mic", 120100], ["began", "system", 120200], ["audio", "mic", "dos"],
            ["tray", "recording-stop"], ["files"], ["advance", 60000, 15000], ["leave"],
        ])) }),
        ),
        (
            "the core does not answer",
            json!({ "answers": {}, "steps": [
            ["start"], ["tray", "recording-start"], ["ipc", "recordingEnabled", true],
            ["advance", 60000, 15000], ["ipc", "recordingStatus"],
        ] }),
        ),
        (
            "an offer",
            json!({ "answers": answers(&json!([soon])), "steps": [
            ["start"], ["advance", 330000, 15000], ["click"], ["ipc", "recordingStatus"],
            ["ipc", "recordingDismiss", "e1:12:05"], ["ipc", "recordingStatus"], ["advance", 60000, 15000],
        ] }),
        ),
        (
            "an offer that is taken",
            json!({ "answers": answers(&json!([soon])), "steps": [
            ["start"], ["advance", 315000, 15000], ["ipc", "recordingStart", "e1:12:05"],
            ["began", "mic", 315100], ["began", "system", 315200], ["audio", "mic", "uno"], ["audio", "system", "dos"],
            ["ipc", "recordingStart", "e1:12:05"], ["files"], ["ipc", "recordingStop"], ["ipc", "recordingStart", "none"],
        ] }),
        ),
        (
            "the only meeting of now",
            json!({ "answers": answers(&json!([long])), "steps": with(opened(), json!([
            ["ipc", "recordingStatus"], ["files"], ["ipc", "recordingCalendar", "@id", null], ["files"],
            ["ipc", "recordingCalendar", "@id", "e1:11:55"], ["ipc", "recordingCalendar", "other", null],
            ["ipc", "recordingCalendar", "@id", "none"], ["ipc", "recordingStop"],
        ])) }),
        ),
        (
            "two meetings",
            json!({ "answers": answers(&json!([long, other])), "steps": with(opened(), json!([
            ["ipc", "recordingStatus"], ["advance", 30000, 15000], ["ipc", "recordingCalendar", "@id", "e2:11:50"],
            ["ipc", "recordingStatus"], ["files"], ["ipc", "recordingStop"],
        ])) }),
        ),
        (
            "the meeting that was chosen stays when the calendar is read again",
            json!({ "answers": answers(&json!([long, other])), "steps": with(opened(), json!([
            ["ipc", "recordingCalendar", "@id", "e2:11:50"], ["advance", 120000, 15000],
            ["ipc", "recordingStatus"], ["files"],
        ])) }),
        ),
        (
            "the meeting of the offer that was taken stays beside another",
            json!({ "answers": answers(&json!([soon, beside])), "steps": [
            ["start"], ["advance", 315000, 15000], ["ipc", "recordingStart", "e1:12:05"],
            ["began", "mic", 315100], ["audio", "mic", "uno"], ["advance", 120000, 15000],
            ["ipc", "recordingStatus"], ["files"],
        ] }),
        ),
        (
            "where the names are read is not asked with the module off",
            json!({ "answers": { "/api/memory/recordings/settings": settings(false) }, "steps": [
            ["start"], ["tray", "recording-window"], ["tray", "recording-tab"], ["advance", 5000, 5000],
        ] }),
        ),
        (
            "a recording with nothing in it",
            json!({ "answers": answers(&none), "steps": [
            ["start"], ["tray", "recording-start"], ["advance", 5000, 5000], ["tray", "recording-stop"],
            ["advance", 5000, 5000], ["files"],
        ] }),
        ),
        (
            "it goes on after the end",
            json!({ "answers": answers(&json!([long])), "steps": with(opened(), json!([
            ["levels", { "mic": 0.2, "system": 0.2 }], ["advance", 1185000, 15000],
            ["levels", { "mic": 0.2, "system": 0.2 }], ["advance", 30000, 15000], ["question", "continue"],
            ["advance", 60000, 15000], ["question", "stop"], ["advance", 600000, 15000], ["question", "stop"], ["files"],
        ])) }),
        ),
        (
            "it ends with the meeting",
            json!({ "answers": answers(&json!([long])), "steps": with(opened(), json!([
            ["advance", 1230000, 15000], ["question", "stop"], ["files"],
        ])) }),
        ),
        (
            "the question does not open",
            json!({ "answers": answers(&json!([long])), "steps": with(opened(), json!([
            ["levels", { "mic": 0.2, "system": 0.2 }], ["set", "asks", false], ["advance", 1230000, 15000],
            ["set", "asks", true], ["advance", 30000, 15000], ["broken"], ["advance", 30000, 15000],
            ["tray", "recording-stop"],
        ])) }),
        ),
        (
            "nobody talks",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["advance", 240000, 15000], ["levels", { "mic": 0.01, "system": 0.0 }], ["advance", 330000, 15000],
            ["levels", { "mic": 0.01 }], ["advance", 15000, 15000], ["advance", 300000, 15000], ["question", "continue"],
            ["advance", 615000, 15000], ["question", "stop"], ["files"],
        ])) }),
        ),
        (
            "the others are silent",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["levels", { "mic": 0.0, "system": 0.1 }], ["click"], ["source", 1], ["advance", 200000, 10000],
            ["levels", { "mic": 0.4, "system": 0.001 }], ["advance", 120000, 10000], ["broken"],
            ["advance", 30000, 10000], ["unreadable"], ["tray", "recording-window"], ["tray", "recording-tab"],
            ["tray", "recording-stop"],
        ])) }),
        ),
        (
            "nothing of the system is heard",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["levels", { "mic": 0.3, "system": 0.0 }], ["advance", 135000, 15000], ["levels", { "mic": 0.3, "system": 0.0 }],
            ["advance", 135000, 15000], ["tray", "recording-stop"],
        ])) }),
        ),
        (
            "a track is lost",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["failed", "system", "cortada 🎧".repeat(60)], ["failed", "system", "otra vez"], ["audio", "system", "tres"],
            ["advance", 5000, 5000], ["files"], ["failed", "mic", "cortada"], ["advance", 5000, 5000], ["files"],
        ])) }),
        ),
        (
            "the disk does not take a track",
            json!({ "answers": answers(&none), "steps": [
            ["start"], ["tray", "recording-start"], ["write", "recordings/@id/mic.webm/x", "no"],
            ["began", "mic", 100], ["began", "system", 200], ["audio", "mic", "uno"], ["audio", "mic", "dos"],
            ["advance", 5000, 5000], ["files"], ["tray", "recording-stop"], ["advance", 5000, 5000], ["files"],
        ] }),
        ),
        (
            "no track opens",
            json!({ "answers": answers(&none), "steps": [
            ["start"], ["tray", "recording-start"], ["failed", "system", "no"], ["advance", 5000, 5000],
            ["failed", "mic", "no"], ["advance", 5000, 5000], ["files"], ["advance", 15000, 5000], ["files"],
        ] }),
        ),
        (
            "a track without audio",
            json!({ "answers": answers(&none), "steps": [
            ["start"], ["tray", "recording-start"], ["began", "mic", 100], ["began", "system", 200],
            ["audio", "mic", "uno"], ["audio", "system", ""], ["tray", "recording-stop"], ["files"],
        ] }),
        ),
        (
            "three hours",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["levels", { "mic": 0.4, "system": 0.4 }], ["set", "asks", false],
            ["advance", 10800000, 60000], ["files"],
        ])) }),
        ),
        (
            "the capture does not end",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["set", "stops", false], ["tray", "recording-stop"], ["ipc", "recordingStop"], ["advance", 2000, 1000],
            ["failed", "mic", "cierra"], ["advance", 8000, 1000], ["files"],
        ])) }),
        ),
        (
            "the capture does not open",
            json!({ "answers": answers(&none), "steps": [
            ["set", "opens", false], ["start"], ["tray", "recording-start"], ["files"],
            ["set", "opens", true], ["advance", 5000, 5000], ["files"], ["tray", "recording-start"], ["ipc", "recordingStatus"],
        ] }),
        ),
        (
            "given up while it opens",
            json!({ "answers": answers(&none), "steps": [
            ["set", "opens_after", 3000], ["start"], ["tray", "recording-start"], ["advance", 1000, 1000],
            ["tray", "recording-start"], ["tray", "recording-stop"], ["advance", 4000, 1000], ["files"],
            ["set", "opens_after", 0], ["tray", "recording-start"], ["began", "mic", 5000], ["audio", "mic", "uno"], ["leave"],
        ] }),
        ),
        (
            // 1.0.3 asks for the permission only on macOS; here the system of the app does.
            "no microphone",
            json!({ "platform": "darwin", "answers": answers(&none), "steps": [
            ["set", "microphone", "denied"], ["start"], ["tray", "recording-start"],
            ["set", "microphone", "not-determined"], ["set", "accepts", false], ["tray", "recording-start"],
            ["set", "accepts", true], ["tray", "recording-start"], ["files"],
        ] }),
        ),
        (
            "the disk fails",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["files"], ["remove", "recordings/@id"], ["audio", "mic", "tres"], ["advance", 5000, 5000], ["files"],
            ["ipc", "recordingStatus"], ["advance", 30000, 15000],
        ])) }),
        ),
        (
            "what was left",
            json!({ "answers": answers(&json!([long])), "steps": [
            ["write", format!("recordings/{old}/meta.json"), meta(old, &json!({}))],
            ["write", format!("recordings/{old}/mic.webm"), "uno"],
            ["write", format!("recordings/{cut}/meta.json"), meta(cut, &json!({ "ended_at": null, "match_calendar_on_save": true }))],
            ["write", format!("recordings/{cut}/mic.webm"), "uno"],
            ["touch", format!("recordings/{cut}/mic.webm"), -60000],
            ["write", format!("recordings/{empty}/meta.json"), meta(empty, &json!({}))],
            ["write", "recordings/otra/mic.webm", "uno"],
            ["write", "recordings/vieja.rejected/mic.webm", "uno"], ["touch", "recordings/vieja.rejected", -2_600_000_000_i64],
            ["write", "recordings/nueva.rejected/mic.webm", "uno"], ["touch", "recordings/nueva.rejected", -1_000_000],
            ["start"], ["advance", 10000, 5000], ["files"],
        ] }),
        ),
        (
            "what was left and the core does not take yet",
            json!({ "answers": {
            "/api/memory/recordings/settings": settings(true),
            "/api/memory/recordings/upcoming": upcoming(&json!([long])),
            "/api/memory/recordings": [{ "status": 503, "body": {} }],
        }, "steps": [
            ["write", format!("recordings/{cut}/meta.json"),
                meta(cut, &json!({ "ended_at": null, "calendar_event": null, "match_calendar_on_save": true }))],
            ["write", format!("recordings/{cut}/mic.webm"), "uno"],
            ["touch", format!("recordings/{cut}/mic.webm"), -60000],
            ["write", format!("recordings/{old}/meta.json"), meta(old, &json!({ "tracks": null }))],
            ["write", format!("recordings/{old}/mic.webm"), "uno"],
            ["touch", format!("recordings/{old}/mic.webm"), -60000],
            ["write", format!("recordings/{empty}/meta.json"), meta(empty, &json!({ "started_at": null }))],
            ["write", format!("recordings/{empty}/mic.webm"), "uno"],
            ["touch", format!("recordings/{empty}/mic.webm"), -60000],
            ["start"], ["advance", 10000, 5000], ["files"],
        ] }),
        ),
        (
            "the core refuses",
            json!({ "answers": {
            "/api/memory/recordings/settings": settings(true), "/api/memory/recordings/upcoming": upcoming(&none),
            "/api/memory/recordings": [{ "status": 503, "body": {} }, { "status": 422, "body": {} }, { "status": 409, "body": {} }],
        }, "steps": [
            ["write", format!("recordings/{old}/meta.json"), meta(old, &json!({}))],
            ["write", format!("recordings/{old}/mic.webm"), "uno"],
            ["write", format!("recordings/{old}/event.json"), "{\"title\":\"Del evento\"}"],
            ["start"], ["advance", 10000, 5000], ["files"], ["advance", 1200000, 60000], ["files"], ["advance", 1200000, 60000],
        ] }),
        ),
        (
            "a copy of the data",
            json!({ "answers": answers(&none), "steps": [
            ["write", format!("recordings/{old}/meta.json"), meta(old, &json!({}))],
            ["write", format!("recordings/{old}/mic.webm"), "uno"],
            ["pause", "g1"], ["start"], ["advance", 6000, 100], ["files"], ["unpause", "g1"], ["advance", 2000, 100], ["files"],
        ] }),
        ),
        (
            "a copy of the data with a recording that the core did not take",
            json!({ "answers": {}, "steps": [
            ["write", format!("recordings/{old}/meta.json"), meta(old, &json!({}))],
            ["write", format!("recordings/{old}/mic.webm"), "uno"],
            ["start"], ["advance", 6000, 100], ["pause", "g1"], ["advance", 2000, 100], ["files"],
        ] }),
        ),
        (
            "a copy that was cut",
            json!({ "answers": answers(&none), "steps": [
            ["write", format!("recordings/{old}/meta.json"), meta(old, &json!({}))],
            ["write", format!("recordings/{old}/mic.webm"), "uno"],
            ["pause", "g1"], ["start"], ["advance", 1000, 100], ["files"], ["abandon", "g1"], ["advance", 1000, 100], ["files"],
        ] }),
        ),
        (
            "copies that are not one",
            json!({ "answers": answers(&none), "steps": [
            ["pause", "g1", { "generation": "g2" }], ["pause", "g3", { "owner": { "token": "x" } }],
            ["write", "recordings/.backup-pause-g4", "nada"], ["start"], ["advance", 1000, 100], ["files"],
        ] }),
        ),
        (
            "it sleeps and wakes",
            json!({ "answers": answers(&json!([soon])), "steps": [
            ["start"], ["wake", true], ["wake", false], ["advance", 5000, 5000], ["leave"], ["advance", 60000, 15000],
        ] }),
        ),
        (
            "who is invited and a meeting without an end nor a platform",
            json!({ "answers": answers(&json!([invited, endless])), "steps": [
            ["start"], ["advance", 330000, 15000], ["ipc", "recordingStatus"],
        ] }),
        ),
        (
            "a meeting that is over and one dismissed are of no recording",
            json!({ "answers": answers(&json!([over, long, other])), "steps": [
            ["start"], ["advance", 30000, 5000], ["ipc", "recordingDismiss", "e1:11:55"],
            ["tray", "recording-start"], ["began", "mic", 30100], ["audio", "mic", "uno"],
            ["ipc", "recordingStatus"], ["files"], ["ipc", "recordingStop"],
        ] }),
        ),
        (
            "a meeting that leaves its calendar",
            json!({ "answers": answers(&json!([listed])), "steps": with(opened(), json!([
            ["files"], ["answer", "/api/memory/recordings/upcoming", read_from("otro")],
            ["advance", 60000, 15000], ["ipc", "recordingStatus"], ["files"],
            ["answer", "/api/memory/recordings/upcoming", read_from("propio")],
            ["advance", 60000, 15000], ["ipc", "recordingStatus"], ["files"], ["ipc", "recordingStop"],
        ])) }),
        ),
        (
            "an answer to a reminder that already left",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["levels", { "mic": 0.2, "system": 0.2 }], ["advance", 360000, 15000],
            ["levels", { "mic": 0.2, "system": 0.2 }], ["advance", 15000, 15000], ["question", "stop"],
            ["advance", 15000, 15000], ["ipc", "recordingStatus"], ["files"], ["ipc", "recordingStop"],
        ])) }),
        ),
        (
            "the end of the meeting moves",
            json!({ "answers": answers(&json!([long])), "steps": with(opened(), json!([
            ["advance", 30000, 15000], ["answer", "/api/memory/recordings/upcoming", upcoming(&json!([moved]))],
            ["advance", 1200000, 15000], ["files"], ["advance", 600000, 15000], ["question", "stop"], ["files"],
        ])) }),
        ),
        (
            "the app leaves",
            json!({ "answers": answers(&none), "steps": with(opened(), json!([
            ["set", "leaving", true], ["leave"], ["tray", "recording-start"], ["advance", 30000, 5000], ["files"],
        ])) }),
        ),
    ]
}

#[test]
fn the_recordings_do_what_the_reference_does() {
    let (given, taken) = (Scratch::new(), Scratch::new());
    let only = std::env::var("ONLY").ok();
    let mut scenarios = scenarios();
    // With the name of another system 1.0.3 does not write its files on Windows.
    let can_run = |scenario: &Value| !cfg!(windows) || scenario["platform"].is_null();
    scenarios.retain(|(name, scenario)| {
        can_run(scenario)
            && only
                .as_ref()
                .is_none_or(|only| name.contains(only.as_str()))
    });
    let placed: Vec<Value> = scenarios
        .iter()
        .enumerate()
        .map(|(at, (_, scenario))| {
            let mut scenario = scenario.clone();
            scenario["folder"] = json!(given.0.join(at.to_string()));
            scenario
        })
        .collect();
    let reference = std::thread::spawn(move || common::over(&placed, "recordings-reference.mjs"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let ours: Vec<Vec<Value>> = scenarios
        .iter()
        .enumerate()
        .map(|(at, (_, scenario))| runtime.block_on(run(scenario, &taken.0.join(at.to_string()))))
        .collect();
    let mut differ = String::new();
    for (at, (theirs, ours)) in reference.join().unwrap().iter().zip(&ours).enumerate() {
        let (name, scenario) = &scenarios[at];
        let text = scenario.to_string();
        let theirs = in_order(
            theirs.as_array().unwrap(),
            &given.0.join(at.to_string()),
            &text,
        );
        let ours = in_order(ours, &taken.0.join(at.to_string()), &text);
        if theirs == ours {
            continue;
        }
        differ += &format!("== {name}\n");
        if only.is_some() {
            differ += &format!("{}\n", ours.join("\n"));
        }
        for (whose, lines, others) in [("1.0.3", &theirs, &ours), ("ours ", &ours, &theirs)] {
            let mut others = others.clone();
            for line in lines {
                if let Some(at) = others.iter().position(|other| other == line) {
                    others.remove(at);
                    continue;
                }
                let line: String = line.chars().take(700).collect();
                differ += &format!("  {whose} {line}\n");
            }
        }
    }
    assert!(differ.is_empty(), "{differ}");
}

#[test]
fn the_names_of_who_talks_are_kept_with_the_recording() {
    let folder = Scratch::new();
    let mut answers = answers(&json!([]));
    // What the core does not take stays in its folder.
    answers["/api/memory/recordings"] = json!([{ "status": 503, "body": {} }]);
    let scenario = json!({ "answers": answers, "steps": with(opened(), json!([
        ["named", 1000, "Ana"], ["named", 2000, "Ana"], ["named", 12000, "Ana"], ["named", 13000, "Bruno"],
        ["tray", "recording-stop"], ["advance", 5000, 5000], ["files"],
    ])) });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let trace = runtime.block_on(run(&scenario, &folder.0));
    let files = trace
        .iter()
        .rev()
        .find(|entry| entry[1] == "files")
        .unwrap();
    let files = files[2].as_object().unwrap();
    let (_, meta) = files
        .iter()
        .find(|(name, _)| name.ends_with("meta.json"))
        .unwrap();
    let began = start_of_time();
    let hint = |at: i64, name: &str| json!({ "at": began + at, "name": name });
    // The same name is kept again after ten seconds.
    assert_eq!(
        meta["speaker_hints"],
        json!([
            hint(1_000, "Ana"),
            hint(12_000, "Ana"),
            hint(13_000, "Bruno")
        ])
    );
}

#[test]
fn a_track_is_in_the_record_of_the_recording_before_it_has_a_file() {
    let folder = Scratch::new();
    let scenario = json!({ "answers": answers(&json!([])), "steps": [
        ["start"], ["tray", "recording-start"], ["heard", "mic", 100, "uno"],
    ] });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(run(&scenario, &folder.0));
    let recording = fs::read_dir(folder.0.join("recordings")).unwrap();
    let recording = recording.map(|entry| entry.unwrap().path());
    let recording = recording.filter(|path| path.is_dir()).last().unwrap();
    let written = |name: &str| {
        fs::metadata(recording.join(name))
            .unwrap()
            .modified()
            .unwrap()
    };
    assert!(written("meta.json") <= written("mic.webm"));
}
