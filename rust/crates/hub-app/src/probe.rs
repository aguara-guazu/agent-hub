//! Only in development builds: a script that runs in the page once it loads, for the tests of the
//! app, which find in a file what it answered.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hub_desktop::modules::transcriptions::{Decision, Question as _};
use serde_json::{Value, json};
use tauri::{Manager as _, WebviewWindow};

use crate::facts;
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

/// `keep` writes a value, `saved` is what was downloaded, `choose` is a choice of the tray, and
/// `question` opens one, answers it and tells what came of it.
pub async fn answer(shell: &Arc<Shell>, args: &[Value]) -> Value {
    match args {
        [Value::String(what), Value::String(choice)] if what == "choose" => shell.choose(choice),
        [Value::String(what), value] if what == "keep" => {
            if let Some(file) = file() {
                let _ = std::fs::write(file.with_extension("json"), value.to_string());
            }
        }
        [Value::String(what)] if what == "saved" => {
            let saved = saved().and_then(|place| std::fs::read_to_string(place).ok());
            return saved.into();
        }
        [Value::String(what)] if what == "question" => return question(shell).await,
        _ => {}
    }
    Value::Null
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
        seen = json!({
            "focused": window.is_focused().ok(),
            "visible": window.is_visible().ok(),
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
    tokio::time::sleep(Duration::from_millis(300)).await;
    json!({ "seen": seen, "text": *lock(&text), "stopped": stopped, "closed": [before, find().is_none()] })
}
