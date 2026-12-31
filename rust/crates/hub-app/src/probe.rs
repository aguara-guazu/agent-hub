//! Only in development builds: a script that runs in the page once it loads, for the tests of the
//! app, which find in a file what it answered.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use tauri::WebviewWindow;

use crate::facts;
use crate::shell::Shell;

fn file() -> Option<PathBuf> {
    facts::variable("AGENTHUB_APP_PROBE").map(PathBuf::from)
}

pub fn run(window: &WebviewWindow) {
    if let Some(script) = file().and_then(|file| std::fs::read_to_string(file).ok()) {
        let _ = window.eval(script);
    }
}

/// `keep` writes a value, and `choose` is a choice of the tray.
pub fn answer(shell: &Arc<Shell>, args: &[Value]) {
    match args {
        [Value::String(what), Value::String(choice)] if what == "choose" => shell.choose(choice),
        [Value::String(what), value] if what == "keep" => {
            if let Some(file) = file() {
                let _ = std::fs::write(file.with_extension("json"), value.to_string());
            }
        }
        _ => {}
    }
}
