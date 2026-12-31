//! Only in development builds: a script that runs in the page once it loads, for the tests of the
//! app, which find in a file what it answered.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hub_desktop::modules::transcriptions::speakers::screens::Window;
use hub_desktop::modules::transcriptions::speakers::session::Choice;
use hub_desktop::modules::transcriptions::speakers::view::{Frame, Region};
use hub_desktop::modules::transcriptions::{Decision, Question as _};
use serde_json::{Value, json};
use tauri::{Manager as _, WebviewWindow};

use crate::facts;
use crate::picker;
use crate::question::{self, Texted};
use crate::shell::{Shell, lock};

fn file() -> Option<PathBuf> {
    facts::variable("AGENTHUB_APP_PROBE").map(PathBuf::from)
}

/// Where a test keeps what the page downloads.
#[cfg_attr(windows, allow(dead_code))]
pub fn saved() -> Option<PathBuf> {
    file().map(|file| file.with_extension("saved"))
}

pub fn run(window: &WebviewWindow) {
    if let Some(script) = file().and_then(|file| std::fs::read_to_string(file).ok()) {
        let _ = window.eval(script);
    }
}

/// `picker` opens the windows that ask what is read for the names, over a picture that does not
/// come from the screen, answers them and tells what came of it. `keep` writes a value, `saved` is what was downloaded, `choose` is a choice of the tray, and
/// `question` opens one, answers it and tells what came of it.
pub async fn answer(shell: &Arc<Shell>, args: &[Value]) -> Value {
    match args {
        [Value::String(what), Value::String(choice)] if what == "choose" => shell.choose(choice),
        [Value::String(what), value] if what == "keep" => {
            if let Some(file) = file() {
                let _ = std::fs::write(file.with_extension("json"), value.to_string());
            }
        }
        [Value::String(what), Value::String(step)] if what == "stage" => mark(step),
        [Value::String(what)] if what == "saved" => {
            let saved = saved().and_then(|place| std::fs::read_to_string(place).ok());
            return saved.into();
        }
        [Value::String(what)] if what == "question" => return question(shell).await,
        [Value::String(what)] if what == "picker" => return picker(shell).await,
        [Value::String(what)] if what == "reopen" => return reopen(shell).await,
        _ => {}
    }
    Value::Null
}

/// The steps of a run, for a test to say where one stopped.
fn mark(step: &str) {
    use std::io::Write as _;

    let Some(file) = file() else {
        return;
    };
    let mut open = std::fs::OpenOptions::new();
    let opened = open.create(true).append(true);
    if let Ok(mut steps) = opened.open(file.with_extension("stage")) {
        let _ = writeln!(steps, "{} {step}", facts::now());
    }
}

const SOON: Duration = Duration::from_secs(20);

async fn question(shell: &Arc<Shell>) -> Value {
    let (tell, mut decided) = tokio::sync::mpsc::unbounded_channel();
    let texted = Texted {
        title: "¿Seguimos?".to_owned(),
        body: "<b>Faro</b> & más".to_owned(),
    };
    let decide = Box::new(move |decision| {
        let _ = tell.send(decision == Decision::Stop);
    });
    let asked = question::ask(&shell.app, &shell.texts, texted, decide);
    let is_question = |(label, _): &(String, WebviewWindow)| label.starts_with("question-");
    let find = || shell.app.webview_windows().into_iter().find(is_question);
    let began = Instant::now();
    let mut seen = Value::Null;
    let mut stopped = None;
    let text = Arc::new(Mutex::new(Value::Null));
    while began.elapsed() < SOON && stopped.is_none() {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let Some((_, window)) = find() else { continue };
        // GTK always says that a window can be minimized and maximized, and only a window manager,
        // which the machine of the tests lacks, keeps one above the others.
        let linux = cfg!(target_os = "linux");
        seen = json!({
            "focused": window.is_focused().ok(),
            "visible": window.is_visible().ok(),
            "decorated": window.is_decorated().ok(),
            "onTop": linux || window.is_always_on_top().unwrap_or(false),
            "resizable": window.is_resizable().ok(),
            "minimizable": !linux && window.is_minimizable().unwrap_or(true),
            "maximizable": !linux && window.is_maximizable().unwrap_or(true),
            "closable": window.is_closable().ok(),
        });
        // The answer to what it shows would not come once it is answered.
        if lock(&text).pointer("/3").is_some_and(|last| *last != "") {
            let _ = window.eval("document.getElementById('stop').click()");
        } else {
            let shows = text.clone();
            let _ = window.eval_with_callback(
                "[...document.querySelectorAll('h1, p, a')].map(it => it.textContent)",
                move |shown| *lock(&shows) = serde_json::from_str(&shown).unwrap_or_default(),
            );
        }
        stopped = decided.try_recv().ok();
    }
    let before = asked.is_closed();
    drop(asked);
    // The window leaves once the thread of the windows gets to it.
    let dropped = Instant::now();
    while find().is_some() && dropped.elapsed() < SOON {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let closed = [before, find().is_none()];
    // One that is left before its window opens does not leave it behind.
    let texted = Texted {
        title: "¿Seguimos?".to_owned(),
        body: String::new(),
    };
    drop(question::ask(
        &shell.app,
        &shell.texts,
        texted,
        Box::new(|_| {}),
    ));
    tokio::time::sleep(Duration::from_secs(2)).await;
    let dropped = find().is_none();
    json!({ "seen": seen, "text": *lock(&text), "stopped": stopped, "closed": closed, "dropped": dropped })
}

/// A click on an element, a press of Esc or a drag over the picture, once the page has it.
fn does(what: &str) -> String {
    format!(
        "(() => {{
           const picture = document.querySelector('img')
           if (!document.body || (picture && !picture.getBoundingClientRect().width)) return
           {what}
         }})()"
    )
}

fn drag(left: f64, top: f64, right: f64, bottom: f64) -> String {
    does(&format!(
        "if (!picture) return
         const box = picture.getBoundingClientRect()
         const at = (type, x, y) => picture.dispatchEvent(new PointerEvent(type, {{
           bubbles: true, clientX: box.left + box.width * x, clientY: box.top + box.height * y
         }}))
         at('pointerdown', {left}, {top}); at('pointerup', {right}, {bottom})"
    ))
}

/// Runs `script` in the window until `asked` answers.
async fn answered<T>(
    shell: &Arc<Shell>,
    asked: impl Future<Output = T>,
    script: &str,
    under: &AtomicBool,
) -> Option<T> {
    let mut asked = std::pin::pin!(asked);
    let began = Instant::now();
    while began.elapsed() < SOON {
        tokio::select! {
            answer = &mut asked => return Some(answer),
            () = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
        for (label, window) in shell.app.webview_windows() {
            if label.starts_with("picker-") {
                if !cfg!(target_os = "linux") && window.is_always_on_top().is_ok_and(|above| !above)
                {
                    under.store(true, Ordering::SeqCst);
                }
                let _ = window.eval(script);
            }
        }
    }
    None
}

async fn picker(shell: &Arc<Shell>) -> Value {
    let windows = |titles: &[&str]| {
        let window = |(id, title): (usize, &&str)| Window {
            id: id as u64 + 7,
            title: (*title).to_owned(),
        };
        titles.iter().enumerate().map(window).collect::<Vec<_>>()
    };
    let choose = || {
        let windows = windows(&["<b>Faro</b>", "Zoom Meeting"]);
        picker::choose(&shell.app, &shell.texts, windows)
    };
    let mark = || {
        let picture = Frame {
            points: vec![120; 640 * 360 * 4],
            width: 640,
            height: 360,
        };
        picker::mark(&shell.app, &shell.texts, picture)
    };
    let click = |id: &str| does(&format!("document.getElementById('{id}')?.click()"));
    let escape = does("dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }))");
    let chosen = |choice: Option<Choice>| match choice {
        Some(Choice::Window { id, marks }) => json!([id, marks]),
        Some(Choice::Without) => "without".into(),
        Some(Choice::Nothing) => "nothing".into(),
        None => Value::Null,
    };
    let marked = |region: Option<Option<Region>>| match region {
        Some(Some(it)) => {
            let rounded = |at: f64| (at * 100.0).round();
            json!([it.x, it.y, it.width, it.height].map(rounded))
        }
        Some(None) => "nothing".into(),
        None => Value::Null,
    };
    // A drag that is too tall leaves the window for the one that follows it.
    let too_tall = drag(0.1, 0.1, 0.6, 0.9);
    let name = drag(0.5, 0.4, 0.25, 0.2);
    let both =
        format!("window.drags = (window.drags || 0) + 1; window.drags > 1 ? {name} : {too_tall}");
    let under = AtomicBool::new(false);
    let told = json!([
        chosen(answered(shell, choose(), &click("marked-1"), &under).await),
        chosen(answered(shell, choose(), &click("automatic-0"), &under).await),
        chosen(answered(shell, choose(), &click("without"), &under).await),
        chosen(answered(shell, choose(), &escape, &under).await),
        marked(answered(shell, mark(), &both, &under).await),
        marked(answered(shell, mark(), &escape, &under).await),
    ]);
    let open = || {
        let labels = shell.app.webview_windows().into_keys();
        labels.filter(|label| label.starts_with("picker-")).count()
    };
    // A window leaves once the thread of the windows gets to it.
    let began = Instant::now();
    while open() > 0 && began.elapsed() < SOON {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let left = open();
    let under = under.load(Ordering::SeqCst);
    json!({ "told": told, "left": left, "under": under })
}

/// Opens a window right after the one before it is destroyed, many times, and tells how many of
/// them are still listed.
async fn reopen(shell: &Arc<Shell>) -> Value {
    let open = || {
        let labels = shell.app.webview_windows().into_keys();
        labels.filter(|label| label.starts_with("picker-")).count()
    };
    for turn in 0..40_u64 {
        let asked = picker::choose(&shell.app, &shell.texts, Vec::new());
        // Long enough for the window to exist, and not the same each time.
        let _ = tokio::time::timeout(Duration::from_millis(40 + turn % 7 * 20), asked).await;
    }
    let began = Instant::now();
    while open() > 0 && began.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let left = open();
    // Two that ask at once, with a window to leave first, open one between them.
    let choose = || picker::choose(&shell.app, &shell.texts, Vec::new());
    let two = async {
        let third = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            tokio::join!(choose(), choose())
        };
        tokio::join!(choose(), third)
    };
    // How many stay open once both have asked. A busy computer takes a while to show one.
    let settles = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let began = Instant::now();
        let mut same = 0;
        while same < 10 && began.elapsed() < Duration::from_secs(15) {
            tokio::time::sleep(Duration::from_millis(100)).await;
            same = if open() == 1 { same + 1 } else { 0 };
        }
        open()
    };
    let seen = tokio::select! {
        _ = two => None,
        open = settles => Some(open),
    };
    let began = Instant::now();
    while open() > 0 && began.elapsed() < SOON {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // With the windows gone there is nothing to wait for.
    crate::window::settled(&shell.app).await;
    let began = Instant::now();
    crate::window::settled(&shell.app).await;
    let at_once = began.elapsed() < Duration::from_secs(1);
    json!([left, seen, at_once])
}
