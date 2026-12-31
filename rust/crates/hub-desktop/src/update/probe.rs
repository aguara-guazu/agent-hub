//! `update-probe.ts`: a health probe of the memory MCP that changes nothing: `initialize` and
//! `tools/list` with the credential the gateways use, not the session token of the desktop.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hub_contracts::Secret;
use hub_mcp::client::Client;
use hub_mcp::http::{HttpOptions, connect};
use hub_mcp::network::loopback_client;

/// Where the core keeps the MCP credential of the memory.
pub fn memory_credential_path(state_dir: &Path) -> PathBuf {
    state_dir.join("memory").join("secrets").join("memory-mcp")
}

async fn tools(base_url: &str, credential_path: &Path, timeout: Duration) -> Option<usize> {
    let credential = tokio::fs::read_to_string(credential_path).await.ok()?;
    let credential = credential.trim();
    if credential.is_empty() {
        return None;
    }
    let channels = connect(HttpOptions {
        client: loopback_client().ok()?,
        url: format!("{base_url}/api/memory/mcp"),
        headers: vec![(
            "Authorization".to_owned(),
            Secret::new(credential.to_owned()),
        )],
        auth: None,
        retry: None,
    })
    .ok()?;
    let client = Client::connect(channels, "agenthub-update-probe", "1.0.0", timeout)
        .await
        .ok()?;
    let found = client.list_tools(timeout).await;
    client.close();
    Some(found.ok()?.len())
}

/// True only when a real MCP client gets at least one tool. It calls none and writes nothing.
pub async fn probe_memory_mcp(base_url: &str, credential_path: &Path, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, tools(base_url, credential_path, timeout))
        .await
        .ok()
        .flatten()
        .is_some_and(|count| count > 0)
}
