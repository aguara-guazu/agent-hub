//! `main.ts`, `recordDesktopVisibility`: tells the hooks of the clients whether the person sees the
//! window.

use std::io::Write as _;
use std::path::Path;

use hub_js::{JsValue, stringify};

/// Only for the account of the person. What cannot be written is told again by the next change.
pub fn record(state_dir: &Path, started: f64, visible: bool, now: i64) {
    #[allow(clippy::cast_precision_loss)]
    let number = |value: i64| JsValue::Number(value as f64);
    let entries = [
        ("pid", number(i64::from(std::process::id()))),
        ("started", JsValue::Number(started)),
        ("visible", JsValue::Bool(visible)),
        ("at", number(now)),
    ];
    let entries = entries.map(|(name, value)| (name.into(), value));
    let state = stringify(&JsValue::Object(entries.into_iter().collect()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(state_dir.join("desktop-visibility.json"));
    let _ = file.and_then(|mut file| file.write_all(state.as_bytes()));
}
