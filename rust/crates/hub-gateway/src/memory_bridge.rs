//! Recognition of the memory upstream (`memory-bridge.ts`).

use url::Url;

pub const MEMORY_META_KEY: &str = "agenthub/agent";
const MEMORY_PATH: &str = "/api/memory/mcp";
const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];

/// Whether the address is the memory server of the local core.
pub fn is_memory_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| LOOPBACK.contains(&host))
            && url.path().trim_end_matches('/') == MEMORY_PATH
    })
}
