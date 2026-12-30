//! Raw detail of failures that leave the crate as a code.

use crate::{Error, Result};
use hub_js::JsValue;
use std::path::Path;
use std::sync::OnceLock;

static SINK: OnceLock<fn(&str)> = OnceLock::new();

/// Where the detail goes; the first call wins. Without one it is discarded.
pub fn set_log_sink(sink: fn(&str)) {
    let _ = SINK.set(sink);
}

/// Writes one `hubLog` event: the data directory that selects the log file, the component, the
/// event name and its fields. Values are not redacted here.
pub type EventSink = fn(&Path, &str, &str, &[(&str, JsValue)]);

static EVENTS: OnceLock<EventSink> = OnceLock::new();

/// Where the events go; the first call wins. Without one they are discarded.
pub fn set_event_sink(sink: EventSink) {
    let _ = EVENTS.set(sink);
}

pub(crate) fn event(directory: &Path, component: &str, event: &str, fields: &[(&str, JsValue)]) {
    if let Some(sink) = EVENTS.get() {
        sink(directory, component, event, fields);
    }
}

/// An event of the `backup` component.
pub(crate) fn backup_event(directory: &Path, event: &str, fields: &[(&str, JsValue)]) {
    self::event(directory, "backup", event, fields);
}

/// Engine messages name schema objects; system errors are reduced to their kind so that no path
/// of the person reaches the log.
pub(crate) fn report(context: &str, error: &Error) {
    let Some(sink) = SINK.get() else {
        return;
    };
    let detail = match error {
        Error::Sqlite { message, errcode } => format!("sqlite {errcode:?}: {message}"),
        Error::Js(_) => "javascript value".to_owned(),
        Error::Rejected { code, .. } => code.clone(),
        Error::Io(cause) => format!("io: {}", cause.kind()),
        Error::Recovery { code, .. } => code.clone().unwrap_or_else(|| "recovery".to_owned()),
        Error::Space { .. } => "insufficient space".to_owned(),
    };
    sink(&format!("{context}: {detail}"));
}

/// Names in the log the file that failed: the person only gets the reason.
pub(crate) trait At<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T, E: Into<Error>> At<T> for Result<T, E> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|cause| {
            let cause = cause.into();
            report(&path.display().to_string(), &cause);
            cause
        })
    }
}
