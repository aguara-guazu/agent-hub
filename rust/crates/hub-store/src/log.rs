//! Raw detail of failures that leave the crate as a code.

use crate::Error;
use std::sync::OnceLock;

static SINK: OnceLock<fn(&str)> = OnceLock::new();

/// Where the detail goes; the first call wins. Without one it is discarded.
pub fn set_log_sink(sink: fn(&str)) {
    let _ = SINK.set(sink);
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
        Error::Space { .. } => "insufficient space".to_owned(),
    };
    sink(&format!("{context}: {detail}"));
}
