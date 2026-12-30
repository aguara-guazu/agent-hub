//! Token consumption of the sessions of the installed Claude Code and Codex agents, read from
//! their files (`usage-consumption/collector.ts` and `client.ts`). No text leaves this process.

pub mod claude;
pub mod codex;
pub mod files;
pub mod kiro;
pub mod origins;

use std::path::{Path, PathBuf};
use std::time::Duration;

use hub_contracts::usage::ConsumptionEvent;
use hub_js::{JsValue, parse_date};
use reqwest::header::AUTHORIZATION;
use tokio::sync::watch;
use url::Url;

use crate::Error;
use crate::chat::client::stopped;
use crate::chat::wire::{grants, is_local, post};
use crate::js::{field, number, object, set, text};
use crate::quota::{now_millis, private_directory};
use crate::state::DaemonState;
use files::{Link, ReadResult};

const CYCLE: Duration = Duration::from_secs(60);
const STALE_LEASE: Duration = Duration::from_secs(300);
const BATCH: usize = 500;
const NOT_FOUND_RETRY: i64 = 3_600_000;
const LINKS_TIMEOUT: Duration = Duration::from_secs(10);
const INGEST_TIMEOUT: Duration = Duration::from_secs(20);

/// The consumption routes of the local hub for one agent.
pub struct ConsumptionClient {
    state: DaemonState,
    pub agent_id: String,
}

fn failure(reason: &str) -> Error {
    Error(reason.into())
}

impl ConsumptionClient {
    pub fn new(state: &DaemonState, agent_id: &str) -> Self {
        Self {
            state: DaemonState::new(state.root()),
            agent_id: agent_id.into(),
        }
    }

    pub fn usage_enabled(&self) -> bool {
        grants(
            self.state.load_snapshot(&self.agent_id).as_ref(),
            "usage_status",
        )
    }

    fn local_url(&self, path: &str) -> Result<(Url, String), Error> {
        if !self.usage_enabled() {
            return Err(failure("usage_disabled"));
        }
        let credentials = self
            .state
            .load_credentials()
            .ok_or_else(|| failure("usage_not_enrolled"))?;
        let url = Url::parse(&credentials.control_plane_url)
            .and_then(|base| base.join(path))
            .map_err(|_| failure("Invalid URL"))?;
        if !is_local(&url) {
            return Err(failure("usage_requires_local_hub"));
        }
        Ok((url, credentials.token))
    }

    /// The sessions linked to the agent, with their cursors.
    pub async fn links(&self) -> Result<Vec<Link>, Error> {
        let (mut url, token) = self.local_url("/api/memory/usage/consumption/links")?;
        url.query_pairs_mut()
            .append_pair("agent_id", &self.agent_id);
        let unreachable = |_| failure("usage_unreachable");
        let client = hub_mcp::network::loopback_client().map_err(unreachable)?;
        let response = client
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .timeout(LINKS_TIMEOUT)
            .send()
            .await
            .map_err(unreachable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error(format!("usage_http_{}", status.as_u16())));
        }
        let body = response.bytes().await.map_err(unreachable)?;
        let body = hub_js::parse(&String::from_utf8_lossy(&body))
            .map_err(|_| failure("usage_invalid_answer"))?;
        Ok(match body.get("items") {
            Some(JsValue::Array(items)) => items.iter().map(Link::from_value).collect(),
            _ => Vec::new(),
        })
    }

    pub async fn ingest(
        &self,
        events: &[ConsumptionEvent],
        cursor: Option<JsValue>,
    ) -> Result<(), Error> {
        let (url, token) = self.local_url("/api/memory/usage/consumption/ingest")?;
        let events = serde_json::to_string(events)
            .ok()
            .and_then(|events| hub_js::parse(&events).ok())
            .ok_or_else(|| failure("usage_invalid_event"))?;
        let mut body = object([("agent_id", text(&self.agent_id)), ("events", events)]);
        if let Some(cursor) = cursor {
            set(&mut body, "cursor", cursor);
        }
        let client =
            hub_mcp::network::loopback_client().map_err(|_| failure("usage_unreachable"))?;
        match post(&client, &url, &token, &body, INGEST_TIMEOUT).await {
            Some((200..=299, _)) => Ok(()),
            Some((status, _)) => Err(Error(format!("usage_http_{status}"))),
            None => Err(failure("usage_unreachable")),
        }
    }
}

/// A link without a session file is searched for at most once an hour.
fn recently_not_found(link: &Link) -> bool {
    link.file_path.is_none()
        && link
            .scan_state
            .get("not_found_at")
            .and_then(JsValue::as_str_units)
            .and_then(|at| parse_date(&at.to_string_lossy()))
            .is_some_and(|at| now_millis() - at < NOT_FOUND_RETRY)
}

fn cursor(link: &Link, file_path: Option<&str>, offset: u64, scan_state: JsValue) -> JsValue {
    object([
        ("hub_session_id", text(&link.hub_session_id)),
        ("native_session_id", text(&link.native_session_id)),
        ("file_path", file_path.map_or(JsValue::Null, text)),
        ("file_offset", number(offset)),
        ("scan_state", scan_state),
    ])
}

/// The lease directory of one agent. As in 1.0.x, creating it succeeds when it already exists,
/// so it does not exclude another process; ingestion dedupes by event key.
fn acquire_lease(directory: &Path) -> bool {
    if private_directory(directory, true).is_ok() {
        return true;
    }
    let stale = std::fs::metadata(directory)
        .and_then(|info| info.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > STALE_LEASE);
    stale
        && std::fs::remove_dir_all(directory).is_ok()
        && private_directory(directory, false).is_ok()
}

/// What a cycle takes from its surroundings.
#[derive(Clone)]
pub struct Sources {
    pub home: PathBuf,
    /// `CLAUDE_CONFIG_DIR`.
    pub claude_dir: Option<String>,
    /// `CODEX_HOME`.
    pub codex_dir: Option<String>,
}

type Reader = fn(&Link, &Sources) -> Option<ReadResult>;

fn reader(cli: &str) -> Option<Reader> {
    match cli {
        "claude_code" => Some(claude::read_session),
        "codex_cli" => Some(codex::read_session),
        _ => None,
    }
}

async fn collect_link(
    client: &ConsumptionClient,
    link: Link,
    sources: &Sources,
) -> Result<(), Error> {
    // Hub team members get only `fleet_runtime` links: their hooks skip hub_fleet sessions.
    // `kiro_env` links have no disk reader.
    let Some(read) = reader(&link.cli_kind) else {
        return Ok(());
    };
    if !["hook", "fleet_runtime"].contains(&link.source.as_str()) || recently_not_found(&link) {
        return Ok(());
    }
    let task = {
        let (link, sources) = (link.clone(), sources.clone());
        tokio::task::spawn_blocking(move || read(&link, &sources))
    };
    // A failed read keeps the cursor for the next cycle.
    let Ok(result) = task.await else {
        return Ok(());
    };
    let Some(result) = result else {
        // The only ingest without events: it stores when the file was searched for.
        let at = hub_contracts::core::now_iso();
        let searched = object([("not_found_at", text(&at))]);
        return client
            .ingest(&[], Some(cursor(&link, None, 0, searched)))
            .await;
    };
    let unchanged = result.file_offset == link.file_offset
        && Some(result.file_path.as_str()) == link.file_path.as_deref()
        && hub_js::stringify(&result.scan_state) == hub_js::stringify(&link.scan_state);
    let next = cursor(
        &link,
        Some(&result.file_path),
        result.file_offset,
        result.scan_state,
    );
    if result.events.is_empty() {
        if !unchanged {
            client.ingest(&[], Some(next)).await?;
        }
        return Ok(());
    }
    let mut batches = result.events.chunks(BATCH).peekable();
    while let Some(batch) = batches.next() {
        let last = batches.peek().is_none();
        client.ingest(batch, last.then(|| next.clone())).await?;
    }
    Ok(())
}

async fn collect_agent(
    state: &DaemonState,
    sources: &Sources,
    agent_id: &str,
) -> Result<(), Error> {
    let client = ConsumptionClient::new(state, agent_id);
    if !client.usage_enabled() {
        return Ok(());
    }
    let lease = state
        .root()
        .join("usage-consumption")
        .join(format!("{agent_id}.lock"));
    if !acquire_lease(&lease) {
        return Ok(());
    }
    let outcome = async {
        for link in client.links().await? {
            collect_link(&client, link, sources).await?;
        }
        Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&lease);
    outcome
}

/// One reading of every agent; a failure of one is retried from its cursor in the next.
pub async fn collect_consumption(state: &DaemonState, sources: &Sources) {
    for (agent_id, snapshot) in state.all_snapshots() {
        if reader(&field(&snapshot, "cli_kind")).is_some() {
            let _ = collect_agent(state, sources, &agent_id).await;
        }
    }
}

/// Reads the session files once a minute until `stop`.
pub async fn run_consumption_collectors(
    state: &DaemonState,
    sources: &Sources,
    stop: &mut watch::Receiver<bool>,
) {
    while !*stop.borrow() {
        collect_consumption(state, sources).await;
        tokio::select! {
            () = stopped(stop) => {}
            () = tokio::time::sleep(CYCLE) => {}
        }
    }
}
