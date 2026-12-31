//! Requests to the core of this computer, with the failures worded as `fetch` words them.

use std::error::Error as _;
use std::io;

/// A client that does not use the proxies of the environment, like `fetch`.
pub fn client() -> Result<reqwest::Client, String> {
    hub_mcp::network::builder()
        .no_proxy()
        .build()
        .map_err(|error| error.to_string())
}

pub const TIMED_OUT: &str = "The operation was aborted due to timeout";

/// `fetch failed (ECONNREFUSED)` and the like.
pub fn failure(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return TIMED_OUT.to_owned();
    }
    let mut source = error.source();
    let mut last = None;
    while let Some(cause) = source {
        if let Some(code) = cause
            .downcast_ref::<io::Error>()
            .and_then(|cause| code_of(cause.kind()))
        {
            return format!("fetch failed ({code})");
        }
        last = Some(cause.to_string());
        source = cause.source();
    }
    match last {
        Some(cause) => format!("fetch failed ({cause})"),
        None => "fetch failed".to_owned(),
    }
}

/// The name that Node gives to a failure of the network.
pub(crate) fn code_of(kind: io::ErrorKind) -> Option<&'static str> {
    Some(match kind {
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        io::ErrorKind::ConnectionReset => "ECONNRESET",
        io::ErrorKind::ConnectionAborted => "ECONNABORTED",
        io::ErrorKind::AddrInUse => "EADDRINUSE",
        io::ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::BrokenPipe => "EPIPE",
        _ => return None,
    })
}
