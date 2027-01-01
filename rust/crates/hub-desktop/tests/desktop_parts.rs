//! The parts of the desktop without windows against the ones of 1.0.3.

#![allow(clippy::unwrap_used)]

mod common;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use common::modules as reference;
use hub_desktop::BoxFuture;
use hub_desktop::active_tile::{Picture, active_tile};
use hub_desktop::autostart_offer::{AutostartOffer, Offer};
use hub_desktop::clients::{Clients, Platform};
use hub_desktop::command::{Failed, Runner, Spawner};
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::modules::schedules::feed::Event;
use hub_desktop::navigation::{Navigation, is_allowed};
use hub_desktop::supervisor::State;
use hub_desktop::tray::{Item, Recording, Shortcut, View, menu, tooltip};
use hub_desktop::update::feed::Release;
use hub_desktop::update::text::Message;
use hub_desktop::version_info::VersionReader;
use serde_json::{Value, json};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
}

fn assert_same(ours: &Value, theirs: &Value) {
    let lines = |value: &Value| serde_json::to_string_pretty(value).unwrap();
    let (ours, theirs) = (lines(ours), lines(theirs));
    let different: Vec<String> = ours
        .lines()
        .zip(theirs.lines())
        .enumerate()
        .filter(|(_, (ours, theirs))| ours != theirs)
        .map(|(at, (ours, theirs))| format!("{at}: {ours}\n   {theirs}"))
        .take(12)
        .collect();
    assert!(ours == theirs, "\n{}", different.join("\n"));
}

#[test]
fn the_texts_are_the_ones_of_1_0_3() {
    let theirs = reference(&[json!({ "mode": "texts" })]).remove(0);
    let texts = Texts::new(Language::Es);
    for (name, language) in [("es", Language::Es), ("en", Language::En)] {
        texts.speak(language);
        let said = theirs["said"][name].as_array().unwrap();
        assert!(said.len() > 100);
        for row in said {
            let key = row[0].as_str().unwrap();
            let plain = texts.text(key, &[]);
            assert_eq!(row[1], plain, "{key}");
            let names = plain.split('{').skip(1);
            let names = names.filter_map(|rest| rest.split_once('}'));
            let values: Vec<(&str, String)> = names
                .map(|(name, _)| (name, format!("<{{title}} {name}>")))
                .collect();
            let values: Vec<(&str, &str)> = values
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            assert_eq!(row[2], texts.text(key, &values), "{key}");
            for (at, count) in [(3, 1), (4, 2), (5, 0)] {
                if let Some(many) = row.get(at) {
                    let key = key.trim_end_matches("_one").trim_end_matches("_other");
                    assert_eq!(*many, texts.many(key, count, &values), "{key}");
                }
            }
        }
    }
    let unknown = json!([
        texts.text("no.such.{key}", &[("key", "x")]),
        texts.many("no.such", 2, &[])
    ]);
    assert_eq!(theirs["unknown"], unknown);
}

#[test]
fn who_listens_is_told_of_another_language() {
    let texts = Texts::new(Language::Es);
    let mut changes = texts.changes();
    texts.speak(Language::Es);
    assert!(!changes.has_changed().unwrap());
    texts.speak(Language::En);
    assert_eq!(*changes.borrow_and_update(), Language::En);
    assert_eq!(texts.language(), Language::En);
}

#[test]
fn only_the_known_routes_are_opened() {
    let id = "0a1b2c3d-0000-4000-8000-00000000000f";
    let long = "a".repeat(80);
    let mut routes: Vec<String> = [
        "/deliveries",
        "/schedules",
        "/settings",
        "/home",
        "/",
        "",
        "/home/",
        "/HOME",
        "/home\n",
        "home",
        "/deliveries/",
        "/deliveries/run_1-X",
        "/deliveries/a/b",
        "/deliveries/a?b",
        "/deliveries/ñ",
        "/schedules?focus=",
        "/schedules?focus=s-1",
        "/schedules?other=s",
        "/schedules?focus=a&b=c",
        "/settings#x",
        "https://agenthub.test/home",
        "/assistants",
        "/assistants/",
        "/assistants/x",
        "/assistants?notice=",
        "/assistants?project=x",
        "/schedules/",
        "//home",
    ]
    .map(str::to_owned)
    .to_vec();
    for start in [
        "/assistants?notice=",
        "/assistants?project=",
        "/assistants/",
        "/deliveries/",
        "/assistants?other=",
    ] {
        routes.push(format!("{start}{id}"));
        routes.push(format!("{start}{}", id.to_uppercase()));
        routes.push(format!("{start}{id}0"));
        routes.push(format!("{start}{}", id.replacen('-', "", 1)));
        routes.push(format!("{start}{}", id.replacen('0', "g", 1)));
        routes.push(format!("{start}{id}\n"));
    }
    for start in ["/deliveries/", "/schedules?focus="] {
        routes.push(format!("{start}{long}"));
        routes.push(format!("{start}{long}a"));
    }
    let theirs = reference(&[json!({ "mode": "routes", "routes": routes })]).remove(0);
    let sent = Arc::new(Mutex::new(Vec::new()));
    let navigation = {
        let sent = sent.clone();
        Navigation::new(move |route: &str| sent.lock().unwrap().push(route.to_owned()))
    };
    let mut log: Vec<Value> = Vec::new();
    for route in &routes {
        let (allowed, taken) = (is_allowed(route), navigation.request(route));
        log.push(json!([route, allowed, taken, navigation.is_listening()]));
        if log.len().is_multiple_of(5) {
            log.push(navigation.attach().into());
        }
        if log.len().is_multiple_of(11) {
            navigation.detach();
        }
    }
    let sent = sent.lock().unwrap().clone();
    assert!(!sent.is_empty());
    assert_same(&json!({ "log": log, "sent": sent }), &theirs);
}

/// As `tray.ts` gives it, without what it leaves out.
fn shown(item: &Item) -> Value {
    match item {
        Item::Separator => json!({ "type": "separator" }),
        Item::Note(label) => json!({ "label": label, "enabled": false }),
        Item::Choice {
            action,
            label,
            enabled,
        } => {
            json!({ "id": action.name(), "label": label, "type": "normal", "enabled": enabled })
        }
        Item::Check {
            action,
            label,
            checked,
        } => {
            json!({ "id": action.name(), "label": label, "type": "checkbox", "checked": checked })
        }
    }
}

#[test]
fn the_menu_of_the_tray_is_the_one_of_1_0_3() {
    let states = [
        State::Stopped,
        State::Starting,
        State::Running,
        State::Restarting,
        State::Stopping,
        State::Failed,
    ];
    let shortcuts = [None, Some(true), Some(false)];
    let recordings = [
        None,
        Some(Recording {
            title: None,
            busy: false,
        }),
        Some(Recording {
            title: None,
            busy: true,
        }),
        Some(Recording {
            title: Some("Reunión {title}".to_owned()),
            busy: false,
        }),
        Some(Recording {
            title: Some(String::new()),
            busy: true,
        }),
    ];
    let mut views = Vec::new();
    for (at, core) in (0..60).zip(states.into_iter().cycle()) {
        views.push(View {
            core,
            window_visible: at % 2 == 0,
            autostart: at % 4 < 2,
            shortcut: shortcuts[at % 3].map(|registered| Shortcut {
                label: "⌘⇧A".to_owned(),
                registered,
            }),
            client_restart: at % 5 == 0,
            quit_status: (at % 7 < 2).then(|| "Cerrando".to_owned()),
            recording: recordings[at % 5].clone(),
        });
    }
    let told = views.iter().map(|view| {
        json!({
            "coreState": view.core.name(),
            "windowVisible": view.window_visible,
            "autostartEnabled": view.autostart,
            "showShortcut": view.shortcut.as_ref()
                .map(|shortcut| json!({ "label": shortcut.label, "registered": shortcut.registered })),
            "clientRestart": view.client_restart,
            "quitStatus": view.quit_status,
            "recording": view.recording.as_ref()
                .map(|recording| json!({ "title": recording.title, "busy": recording.busy })),
        })
    });
    let scenario =
        json!({ "mode": "tray", "views": told.collect::<Vec<_>>(), "shortcuts": [null, "⌘⇧A"] });
    let mut theirs = reference(&[scenario]).remove(0);
    for language in theirs.as_array_mut().unwrap() {
        for menu in language["menus"].as_array_mut().unwrap() {
            for item in menu.as_array_mut().unwrap() {
                if item["type"] == "normal" && item.get("enabled").is_none() {
                    item["enabled"] = true.into();
                }
            }
        }
    }
    let ours = [Language::Es, Language::En].map(|language| {
        let texts = Texts::new(language);
        let menus = views.iter().map(|view| menu(view, &texts).iter().map(shown).collect::<Vec<_>>());
        json!({ "menus": menus.collect::<Vec<_>>(), "tips": [tooltip(None, &texts), tooltip(Some("⌘⇧A"), &texts)] })
    });
    let sorted =
        |value: &Value| -> Value { serde_json::from_str(&common::canonical(value)).unwrap() };
    assert_same(&sorted(&ours.to_vec().into()), &sorted(&theirs));
}

#[test]
fn the_version_is_asked_as_often_as_1_0_3_does() {
    let release = |version: &str| json!({ "version": version, "notes": "", "page": "https://p", "assets": [] });
    let steps = json!([
        [0, "fail"],
        [59_999, release("1.0.4")],
        [1, release("1.0.4")],
        [3_599_999, release("1.0.5")],
        [1, release("1.0.3")],
        [3_600_000, release("1.0.2")],
        [3_600_000, null],
        [60_000, release("nope")],
        [60_000, release("v2.0.0")],
        [3_600_000, "fail"],
        [10, release("1.0.4")],
    ]);
    let theirs =
        reference(&[json!({ "mode": "version", "current": "1.0.3", "steps": steps })]).remove(0);
    let clock = Arc::new(AtomicI64::new(
        hub_js::parse_date("2026-12-30T12:00:00.000Z").unwrap(),
    ));
    let next = Arc::new(Mutex::new(Value::Null));
    let asked = Arc::new(AtomicI64::new(0));
    let reader = {
        let (clock, next, asked) = (clock.clone(), next.clone(), asked.clone());
        let published = Arc::new(move || {
            asked.fetch_add(1, Ordering::SeqCst);
            let next = next.lock().unwrap().clone();
            let answer: BoxFuture<'static, Result<Option<Release>, Message>> =
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    if next == "fail" {
                        return Err(Message::GithubUnreachable);
                    }
                    let text = |key: &str| next[key].as_str().unwrap().to_owned();
                    Ok((!next.is_null()).then(|| Release {
                        version: text("version"),
                        notes: String::new(),
                        page: text("page"),
                        assets: Vec::new(),
                    }))
                });
            answer
        });
        VersionReader::new(
            "1.0.3".to_owned(),
            published,
            Arc::new(move || clock.load(Ordering::SeqCst)),
        )
    };
    let mut told: Vec<Value> = Vec::new();
    runtime().block_on(async {
        for step in steps.as_array().unwrap() {
            clock.fetch_add(step[0].as_i64().unwrap(), Ordering::SeqCst);
            *next.lock().unwrap() = step[1].clone();
            let both = tokio::join!(reader.read(), reader.read());
            for info in [both.0, both.1] {
                told.push(json!({
                    "current": info.current, "latest": info.latest, "page": info.page, "state": info.state,
                    "checkedAt": hub_js::iso_string(info.checked_at),
                }));
            }
            told.push(asked.load(Ordering::SeqCst).into());
        }
    });
    assert_same(&told.into(), &theirs);
}

#[derive(Default)]
struct Tools {
    runs: Mutex<HashMap<String, Vec<i64>>>,
    trace: Mutex<Vec<Value>>,
}

impl Runner for Tools {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: Vec<OsString>,
    ) -> BoxFuture<'a, Result<String, Failed>> {
        let args: Vec<_> = args
            .iter()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect();
        self.trace
            .lock()
            .unwrap()
            .push(json!(["run", command, args]));
        let mut runs = self.runs.lock().unwrap();
        let code = match runs.get_mut(command) {
            Some(queue) if queue.len() > 1 => queue.remove(0),
            Some(queue) => queue[0],
            None => 1,
        };
        Box::pin(async move {
            if code == 0 {
                Ok(String::new())
            } else {
                Err(Failed::default())
            }
        })
    }
}

impl Spawner for Tools {
    fn spawn(&self, command: &Path, args: &[&str]) -> Result<(), String> {
        let command = command.to_str().unwrap();
        self.trace
            .lock()
            .unwrap()
            .push(json!(["launch", command, args]));
        Ok(())
    }
}

#[test]
fn claude_desktop_starts_again_as_in_1_0_3() {
    let scenario = |platform: &str, runs: Value, files: Value, local: Value| json!({ "mode": "restart", "platform": platform, "runs": runs, "files": files, "local": local });
    let local = "C:\\Users\\ana\\AppData\\Local";
    let classic = format!("{local}\\AnthropicClaude\\claude.exe");
    let store = format!("{local}\\Microsoft\\WindowsApps\\Claude.exe");
    let mut scenarios = vec![
        scenario("linux", json!({ "pgrep": [0] }), json!([]), json!(null)),
        scenario(
            "darwin",
            json!({ "pgrep": [1], "open": [0] }),
            json!([]),
            json!(null),
        ),
        scenario(
            "darwin",
            json!({ "pgrep": [1], "open": [1] }),
            json!([]),
            json!(null),
        ),
        scenario(
            "darwin",
            json!({ "pgrep": [0, 0, 0, 0, 1], "osascript": [0], "open": [0] }),
            json!([]),
            json!(null),
        ),
        scenario(
            "darwin",
            json!({ "pgrep": [0, 0, 1], "osascript": [1], "pkill": [0], "open": [0] }),
            json!([]),
            json!(null),
        ),
        scenario(
            "darwin",
            json!({ "pgrep": [0], "osascript": [0], "open": [0] }),
            json!([]),
            json!(null),
        ),
        scenario(
            "darwin",
            json!({ "pgrep": [0, 0, 1], "osascript": [0], "open": [1] }),
            json!([]),
            json!(null),
        ),
        scenario(
            "win32",
            json!({ "powershell": [1] }),
            json!([classic, store]),
            json!(local),
        ),
        scenario(
            "win32",
            json!({ "powershell": [1] }),
            json!([store]),
            json!(format!("{local}\\")),
        ),
        scenario(
            "win32",
            json!({ "powershell": [0, 0, 0, 0, 1] }),
            json!([]),
            json!(local),
        ),
        scenario(
            "win32",
            json!({ "powershell": [0] }),
            json!([classic]),
            json!(local),
        ),
        scenario(
            "win32",
            json!({ "powershell": [1] }),
            json!([classic]),
            json!(null),
        ),
        scenario("win32", json!({ "powershell": [1] }), json!([]), json!("")),
    ];
    scenarios[4]["language"] = "en".into();
    let theirs = reference(&scenarios);
    for (scenario, theirs) in scenarios.iter().zip(theirs) {
        let tools = Arc::new(Tools {
            runs: Mutex::new(serde_json::from_value(scenario["runs"].clone()).unwrap()),
            trace: Mutex::default(),
        });
        static FILES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        *FILES.lock().unwrap() = serde_json::from_value(scenario["files"].clone()).unwrap();
        let clients = Clients {
            platform: match scenario["platform"].as_str().unwrap() {
                "darwin" => Platform::MacOs,
                "win32" => Platform::Windows,
                _ => Platform::Linux,
            },
            local_data: scenario["local"].as_str().map(str::to_owned),
            runner: tools.clone(),
            spawner: tools.clone(),
            exists: |path| FILES.lock().unwrap().iter().any(|file| file == path),
        };
        let english = scenario.get("language").is_some();
        let texts = Texts::new(if english { Language::En } else { Language::Es });
        let (answers, waited) = runtime().block_on(async {
            let began = tokio::time::Instant::now();
            let mut answers: Vec<Value> = Vec::new();
            for kind in ["claude_desktop", "kiro"] {
                answers.push(clients.can_restart(kind).into());
                answers.push(clients.is_running(kind).await.into());
                let outcome = clients.restart(kind, &texts).await;
                answers.push(json!({ "ok": outcome.ok, "detail": outcome.detail }));
            }
            (answers, u64::try_from(began.elapsed().as_millis()).unwrap())
        });
        let trace = tools.trace.lock().unwrap().clone();
        assert_same(
            &json!({ "answers": answers, "trace": trace, "waited": waited }),
            &theirs,
        );
    }
}

#[derive(Default)]
struct Person {
    state: Mutex<HashMap<String, bool>>,
    trace: Mutex<Vec<Value>>,
}

impl Person {
    fn is(&self, what: &str) -> bool {
        self.state.lock().unwrap().get(what) == Some(&true)
    }

    fn write(&self, entry: Value) {
        self.trace.lock().unwrap().push(entry);
    }
}

impl Offer for Person {
    fn is_enabled(&self) -> bool {
        self.is("enabled")
    }
    fn enable(&self) {
        self.write(json!(["enable", true]));
    }
    fn was_offered(&self) -> bool {
        self.is("offered")
    }
    fn mark_offered(&self) {
        self.write("mark".into());
    }
    fn ask(&self) -> BoxFuture<'_, bool> {
        self.write("ask".into());
        Box::pin(async {
            tokio::task::yield_now().await;
            self.is("accepts")
        })
    }
}

#[test]
fn to_start_with_the_computer_is_offered_once() {
    let event = |kind: &str| json!({ "seq": 1, "type": kind, "actor_kind": "human" });
    let created = json!([event("schedule.updated"), event("schedule.created")]);
    let step = |events: &Value, enabled: bool, offered: bool, accepts: bool| json!({ "events": events, "enabled": enabled, "offered": offered, "accepts": accepts });
    let steps = json!([
        step(&json!([]), false, false, true),
        step(&json!([event("schedule.updated")]), false, false, true),
        step(&created, true, false, true),
        step(&created, false, true, true),
        step(&created, false, false, false),
        step(&created, false, false, true),
    ]);
    let theirs = reference(&[json!({ "mode": "offer", "steps": steps })]).remove(0);
    let person = Arc::new(Person::default());
    let offer = AutostartOffer::new(person.clone());
    runtime().block_on(async {
        for step in steps.as_array().unwrap() {
            for name in ["enabled", "offered", "accepts"] {
                let mut state = person.state.lock().unwrap();
                state.insert(name.to_owned(), step[name].as_bool().unwrap());
            }
            let events: Vec<Event> = serde_json::from_value(step["events"].clone()).unwrap();
            tokio::join!(offer.consider(&events), offer.consider(&events));
            person.write("end".into());
        }
    });
    assert_same(&person.trace.lock().unwrap().clone().into(), &theirs);
}

/// Always the same ones, so that a failure can be repeated.
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % limit as u64).unwrap()
    }
}

struct Canvas {
    points: Vec<u8>,
    width: usize,
    height: usize,
}

impl Canvas {
    fn paint(&mut self, x: usize, y: usize, color: [usize; 3]) {
        if x < self.width && y < self.height {
            let at = 4 * (y * self.width + x);
            for (channel, value) in color.into_iter().enumerate() {
                self.points[at + channel] = u8::try_from(value.min(255)).unwrap();
            }
        }
    }

    fn outline(
        &mut self,
        [x, y, width, height]: [usize; 4],
        thick: usize,
        color: [usize; 3],
        dice: &mut Dice,
    ) {
        let noise = dice.below(20);
        for ring in 0..thick {
            for along in 0..=width {
                let color = color.map(|value| value + dice.below(noise + 1));
                self.paint(x + along, y + ring, color);
                self.paint(x + along, y + height - ring, color);
            }
            for along in 0..=height {
                self.paint(x + ring, y + along, color);
                self.paint(x + width - ring, y + along, color);
            }
        }
    }
}

fn picture(dice: &mut Dice) -> Canvas {
    let (width, height) = (170 + dice.below(60), 100 + dice.below(60));
    let mut canvas = Canvas {
        points: vec![30; 4 * width * height],
        width,
        height,
    };
    for _ in 0..dice.below(400) {
        let (x, y) = (dice.below(width), dice.below(height));
        canvas.paint(x, y, [dice.below(256), dice.below(256), dice.below(256)]);
    }
    for _ in 0..=dice.below(3) {
        let place = [
            dice.below(80),
            dice.below(50),
            70 + dice.below(80),
            40 + dice.below(60),
        ];
        let mut color = [dice.below(120), dice.below(120), dice.below(120)];
        color[dice.below(3)] = 90 + dice.below(160);
        canvas.outline(place, 1 + dice.below(4), color, dice);
        if dice.below(3) == 0 {
            // The first row is blurred, as when a screen is shared.
            let [x, y, width, _] = place;
            for along in 0..=width {
                canvas.paint(x + along, y, color.map(|value| value * 3 / 4 + 10));
            }
        }
    }
    canvas
}

/// Lines and tiles that are, by one point, on each side of what is taken for a tile.
fn at_the_limits() -> Vec<Canvas> {
    let green = [20, 200, 60];
    let draw = |[width, height]: [usize; 2], lines: &[[usize; 4]], other: [usize; 3]| {
        let mut canvas = Canvas {
            points: vec![30; 4 * width * height],
            width,
            height,
        };
        // Each line from one point to another; the last one with the other color.
        for (at, [x, y, end, bottom]) in lines.iter().enumerate() {
            let color = if at + 1 == lines.len() { other } else { green };
            for x in *x..=*end {
                (*y..=*bottom).for_each(|y| canvas.paint(x, y, color));
            }
        }
        canvas
    };
    // Above, below, left and right.
    let tile = |[x, y, end, bottom]: [usize; 4], [left, right]: [usize; 2]| {
        [
            [x, y, end, y],
            [x + left, bottom, end + right, bottom],
            [x, y, x, bottom],
            [end, y, end, bottom],
        ]
    };
    let mut all = Vec::new();
    for by in 0..3 {
        let (wide, whole) = ([240, 200], [10, 10, 100, 70]);
        all.push(draw(wide, &tile([10, 10, 89 + by, 70], [0, 0]), green));
        all.push(draw(wide, &tile([10, 10, 100, 189 + by], [0, 0]), green));
        all.push(draw(wide, &tile([10, 10, 100, 56 + by], [0, 0]), green));
        all.push(draw(wide, &tile(whole, [7 + by, 0]), green));
        all.push(draw(wide, &tile(whole, [0, 7 + by]), green));
        for apart in [[9 + by, 0], [0, 9 + by]] {
            let other = [10 + apart[0], 10 + apart[1], 100 + apart[0], 70 + apart[1]];
            let both = [tile(whole, [0, 0]), tile(other, [0, 0])].concat();
            all.push(draw(wide, &both, green));
        }
        let lower = [tile(whole, [0, 0]), tile([10, 10, 100, 79 + by], [0, 0])].concat();
        all.push(draw(wide, &lower, green));
        // The right side of another color.
        all.push(draw(
            wide,
            &tile(whole, [0, 0]),
            [20 + 34 + by, 200, 60 + 35],
        ));
        // Against the last column and the last row.
        all.push(draw([100 + by, 200], &tile(whole, [0, 0]), green));
        all.push(draw([240, 70 + by], &tile(whole, [0, 0]), green));
    }
    all
}

#[test]
fn who_talks_is_found_in_the_same_pictures() {
    let mut dice = Dice(0x2545_f491_4f6c_dd1d);
    let mut canvases: Vec<Canvas> = (0..160).map(|_| picture(&mut dice)).collect();
    for (width, height) in [(0, 0), (1, 1), (2, 60), (100, 2)] {
        canvases.push(Canvas {
            points: vec![200; 4 * width * height],
            width,
            height,
        });
    }
    let limits = at_the_limits();
    let first = canvases.len();
    canvases.extend(limits);
    let pictures: Vec<Value> = canvases
        .iter()
        .map(|canvas| {
            let points = base64::engine::general_purpose::STANDARD.encode(&canvas.points);
            json!({ "points": points, "width": canvas.width, "height": canvas.height })
        })
        .collect();
    let theirs = reference(&[json!({ "mode": "tiles", "pictures": pictures })]).remove(0);
    let found = |canvas: &Canvas| {
        let Canvas {
            points,
            width,
            height,
        } = canvas;
        let picture = Picture {
            points,
            width: *width,
            height: *height,
        };
        active_tile(&picture).map(
            |tile| json!({ "x": tile.x, "y": tile.y, "width": tile.width, "height": tile.height }),
        )
    };
    let ours: Vec<Option<Value>> = canvases.iter().map(found).collect();
    let many = ours.iter().flatten().count();
    assert!((20..140).contains(&many), "{many}");
    let limits = ours[first..].iter().flatten().count();
    assert!((10..25).contains(&limits), "{limits}");
    assert_same(&json!(ours), &theirs);
}

#[cfg(unix)]
mod monitor {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Duration;

    use hub_desktop::monitor::{Programs, open};
    use tokio::sync::mpsc;

    use super::*;
    use common::Scratch;

    enum Told {
        Heard(Vec<u8>),
        Lost,
    }

    fn program(folder: &Path, name: &str, script: &str) {
        let path = folder.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    async fn ours(folder: &Path, stop_after: bool) -> Value {
        let (tell, mut told) = mpsc::unbounded_channel();
        let lost = tell.clone();
        let programs = Programs {
            parec: folder.join("parec"),
            pw_record: folder.join("pw-record"),
        };
        let mut monitor = Some(open(
            programs,
            move |bytes| tell.send(Told::Heard(bytes.to_vec())).unwrap_or(()),
            move || lost.send(Told::Lost).unwrap_or(()),
        ));
        let (mut heard, mut lost) = (Vec::new(), 0);
        while let Some(next) = told.recv().await {
            match next {
                Told::Heard(bytes) => heard.extend(bytes),
                Told::Lost => lost += 1,
            }
            if stop_after {
                monitor.take();
            }
        }
        json!({ "heard": String::from_utf8(heard).unwrap(), "lost": lost })
    }

    #[test]
    fn what_the_computer_plays_is_recorded_as_in_1_0_3() {
        let says = |text: &str| {
            format!("printf '{text}:'; for word in \"$@\"; do printf '[%s]' \"$word\"; done")
        };
        let cases = [
            (None, None, false),
            (Some(says("pulse")), Some(says("pipewire")), false),
            (Some("exit 1".to_owned()), Some(says("pipewire")), false),
            (None, Some(says("pipewire")), false),
            (Some("exit 0".to_owned()), None, false),
            (
                Some("printf pulse; exec /bin/sleep 30".to_owned()),
                Some(says("pipewire")),
                true,
            ),
        ];
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        for (at, (parec, pw_record, stop)) in cases.into_iter().enumerate() {
            let folder = Scratch::new();
            for (name, script) in [("parec", parec), ("pw-record", pw_record)] {
                if let Some(script) = script {
                    program(&folder.0, name, &script);
                }
            }
            let scenario = json!({ "mode": "monitor", "folder": folder.0, "stopAfter": stop });
            let theirs = reference(&[scenario]).remove(0);
            let limit = Duration::from_secs(20);
            let ours = runtime
                .block_on(async { tokio::time::timeout(limit, ours(&folder.0, stop)).await });
            assert_eq!(ours.unwrap(), theirs, "{at}");
        }
    }
}

#[test]
fn the_programs_of_the_person_do_not_take_the_libraries_of_the_image() {
    let changes = |variables: &[(&str, &str)]| {
        let variables = variables.iter();
        let variables =
            variables.map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let text = |value: OsString| value.into_string().unwrap();
        hub_desktop::appimage::changes(variables)
            .into_iter()
            .map(|(name, value)| (text(name), value.map(text)))
            .collect::<Vec<_>>()
    };
    let with = |folder: &str| {
        changes(&[
            ("PATH", "/tmp/.mount_x/usr/bin:/usr/bin:/tmp/.mount_xy/bin"),
            ("APPDIR", folder),
            ("GTK_PATH", "/tmp/.mount_x/usr/lib/gtk-3.0"),
            ("XDG_DATA_DIRS", "/tmp/.mount_x/usr/share:/usr/share:"),
            ("GDK_BACKEND", "x11"),
            ("APPIMAGE", "/home/a/AgentHub.AppImage"),
            ("HOME", "/home/a"),
        ])
    };
    let changed = |name: &str, value: Option<&str>| (name.to_owned(), value.map(str::to_owned));
    let expected = [
        changed("PATH", Some("/usr/bin:/tmp/.mount_xy/bin")),
        changed("APPDIR", None),
        changed("GTK_PATH", None),
        changed("XDG_DATA_DIRS", Some("/usr/share")),
        changed("GDK_BACKEND", None),
        changed("APPIMAGE", None),
    ];
    assert_eq!(with("/tmp/.mount_x"), expected);
    assert_eq!(with("/tmp/.mount_x/"), expected);
    assert_eq!(with(""), []);
    assert_eq!(
        changes(&[("GDK_BACKEND", "wayland"), ("PATH", "/usr/bin")]),
        []
    );
}

#[test]
fn the_image_of_another_program_is_not_the_one_of_this_app() {
    let image = |folder: &str, image: &str| {
        let program = Path::new("/tmp/.mount_x/usr/bin/Agent Hub");
        hub_desktop::appimage::image_of(program, folder.into(), image.into())
    };
    let ours = "/home/a/AgentHub.AppImage";
    assert_eq!(image("/tmp/.mount_x", ours), Some(ours.into()));
    for (folder, file) in [
        ("/tmp/.mount_other", "/home/a/Terminal.AppImage"),
        ("/tmp/.mount_xy", "/home/a/Terminal.AppImage"),
        ("", ours),
        ("/tmp/.mount_x", ""),
    ] {
        assert_eq!(image(folder, file), None, "{folder} {file}");
    }
}

#[test]
#[allow(clippy::panic)]
fn a_task_that_panics_is_told_in_the_log() {
    let told = Arc::new(Mutex::new(Vec::new()));
    let lines = told.clone();
    hub_desktop::record_panics(Arc::new(move |line| {
        lines.lock().unwrap().push(line.to_owned());
    }));
    let task = std::thread::spawn(|| panic!("what went wrong"));
    assert!(task.join().is_err());
    let told = told.lock().unwrap();
    let found = told.iter().any(|line| {
        line.starts_with("[desktop] panicked at ") && line.ends_with("\nwhat went wrong")
    });
    assert!(found, "{told:?}");
}
