//! Protocol revisions and error codes.

pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
/// Assumed for an HTTP request without `mcp-protocol-version`.
pub const DEFAULT_NEGOTIATED_PROTOCOL_VERSION: &str = "2025-03-26";
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    LATEST_PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

pub fn is_supported(version: &str) -> bool {
    SUPPORTED_PROTOCOL_VERSIONS.contains(&version)
}

/// The revision a server answers `initialize` with: the requested one when supported.
pub fn negotiate(requested: &str) -> &str {
    if is_supported(requested) {
        requested
    } else {
        LATEST_PROTOCOL_VERSION
    }
}

pub mod error_code {
    pub const CONNECTION_CLOSED: i64 = -32000;
    pub const REQUEST_TIMEOUT: i64 = -32001;
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
}
