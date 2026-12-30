//! The gateway over stdio, as `agenthub gateway --agent <id>` (`headless.ts`).
//!
//! The client starts it as a child and talks over stdin and stdout: it opens no port. It reads
//! the snapshot the core writes, notices panel changes without restarting and, with a URL and a
//! token, reports every call. Nothing but the protocol goes to stdout.
//!
//! Variables: `AGENTHUB_GATEWAY_SNAPSHOT` (required), `AGENTHUB_GATEWAY_AGENT` (required, or
//! `--agent`), `AGENTHUBD_URL`, `AGENTHUB_GATEWAY_TOKEN` and `AGENTHUB_OAUTH_DIR`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hub_contracts::Secret;
use hub_mcp::network::loopback_client;
use hub_mcp::oauth::OAuthStore;
use hub_mcp::stdio::stdio;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Url};

use crate::audit::HttpReporter;
use crate::js::{object, string};
use crate::memory_outbox::{MemoryOutbox, integration_directory};
use crate::policy::{PolicyStore, SnapshotView};
use crate::runtime::{ConnectionPool, PoolOptions, container_engine_available, default_runtimes};
use crate::secrets::SecretResolver;
use crate::server::{GatewayOptions, GatewayServer, OnListed, RefreshPolicy};

const REPORT_TIMEOUT: Duration = Duration::from_millis(1000);
const REFRESH_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long closing waits for queued responses to reach stdout.
const FLUSH_TIMEOUT: Duration = Duration::from_millis(1000);

pub struct HeadlessOptions {
    pub agent_instance_id: String,
    pub snapshot_path: PathBuf,
    pub control_plane_url: Option<String>,
    pub token: Option<Secret>,
    pub oauth_dir: Option<PathBuf>,
}

/// The value of `--name <value>` or `--name=<value>`, the last one winning.
fn argument<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    let mut found = None;
    let mut arguments = argv.iter();
    while let Some(argument) = arguments.next() {
        if argument == "--agent" || argument == "--snapshot" {
            let value = arguments.next();
            if argument == name {
                found = value.map(String::as_str).or(found);
            }
        } else if let Some(value) = argument
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('='))
        {
            found = Some(value);
        }
    }
    found
}

pub fn resolve_options(
    argv: &[String],
    env: impl Fn(&str) -> Option<String>,
) -> Result<HeadlessOptions, String> {
    let filled = |value: Option<String>| value.filter(|value| !value.is_empty());
    let pick = |flag: &str, variable: &str| {
        filled(
            argument(argv, flag)
                .map(str::to_owned)
                .or_else(|| env(variable)),
        )
    };
    let agent_instance_id = pick("--agent", "AGENTHUB_GATEWAY_AGENT")
        .ok_or("falta el id del agente: pase --agent <id> o AGENTHUB_GATEWAY_AGENT")?;
    let snapshot_path = pick("--snapshot", "AGENTHUB_GATEWAY_SNAPSHOT")
        .ok_or("falta la ruta del snapshot: AGENTHUB_GATEWAY_SNAPSHOT")?;
    Ok(HeadlessOptions {
        agent_instance_id,
        snapshot_path: snapshot_path.into(),
        control_plane_url: filled(env("AGENTHUBD_URL")),
        token: filled(env("AGENTHUB_GATEWAY_TOKEN")).map(Secret::new),
        oauth_dir: filled(env("AGENTHUB_OAUTH_DIR")).map(PathBuf::from),
    })
}

/// The API of the core behind a configured URL.
fn api_url(url: &str) -> String {
    let base = url.trim_end_matches('/');
    format!("{}/api", base.strip_suffix("/api").unwrap_or(base))
}

#[derive(Clone)]
struct ControlPlane {
    client: Client,
    api: String,
    token: Secret,
    agent: String,
}

impl ControlPlane {
    fn authorization(&self) -> String {
        format!("Bearer {}", self.token.expose())
    }

    /// The core is the authority of a call: a saved OFF applies before the next poll of the file.
    /// Unreachable, the last valid policy stays.
    async fn refresh(&self, store: &PolicyStore) {
        let Ok(mut url) = Url::parse(&self.api) else {
            return;
        };
        if let Ok(mut path) = url.path_segments_mut() {
            path.extend(["policy", "snapshot", self.agent.as_str()]);
        }
        url.query_pairs_mut()
            .append_pair("known_hash", &store.current().snapshot_hash);
        let request = self
            .client
            .get(url)
            .header(AUTHORIZATION, self.authorization())
            .header(CONTENT_TYPE, "application/json")
            .timeout(REFRESH_TIMEOUT);
        let Ok(response) = request.send().await else {
            return;
        };
        match response.status().as_u16() {
            401 | 403 | 404 => {
                let _ = store.replace(SnapshotView::empty(&self.agent));
            }
            200..=299 => {
                let view = response
                    .text()
                    .await
                    .ok()
                    .and_then(|body| hub_js::parse(&body).ok())
                    .and_then(|body| SnapshotView::from_snapshot(&body.to_serde()).ok());
                // The snapshot of another agent is refused.
                if let Some(view) = view {
                    let _ = store.replace(view);
                }
            }
            _ => {}
        }
    }

    fn report_listed(&self, hash: &str) {
        let body = object([
            ("agent_id", string(&self.agent)),
            ("listed_hash", string(hash)),
            ("connected", hub_js::JsValue::Bool(true)),
        ]);
        let request = self
            .client
            .post(format!("{}/sync/report", self.api))
            .header(AUTHORIZATION, self.authorization())
            .header(CONTENT_TYPE, "application/json")
            .body(hub_js::stringify(&body))
            .timeout(REPORT_TIMEOUT);
        tokio::spawn(async move {
            let _ = request.send().await;
        });
    }
}

/// The store, the pool and the server of one agent, not yet connected.
pub async fn build_headless_gateway(
    options: HeadlessOptions,
) -> Result<(GatewayServer, Arc<ConnectionPool>), String> {
    let agent = options.agent_instance_id.clone();
    let store = Arc::new(PolicyStore::on_disk(&agent, &options.snapshot_path));
    let runtimes = default_runtimes(
        Arc::new(SecretResolver::default()),
        options.oauth_dir.map(OAuthStore::new),
    );
    let pool = Arc::new(ConnectionPool::new(
        runtimes,
        PoolOptions {
            container_engine: container_engine_available().await,
            ..PoolOptions::default()
        },
    ));
    let state = options
        .snapshot_path
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let mut gateway = GatewayOptions {
        hub_url: options.control_plane_url.clone(),
        outbox: Some(MemoryOutbox::new(integration_directory(&state, &agent))),
        ..GatewayOptions::default()
    };
    if let (Some(url), Some(token)) = (&options.control_plane_url, options.token) {
        let control = ControlPlane {
            client: loopback_client().map_err(|error| error.to_string())?,
            api: api_url(url),
            token: token.clone(),
            agent: agent.clone(),
        };
        gateway.reporter = Some(
            HttpReporter::new(control.client.clone(), &control.api, token)
                .with_timeout(REPORT_TIMEOUT),
        );
        let (refreshed, target) = (control.clone(), Arc::clone(&store));
        let refresh: RefreshPolicy = Box::new(move || {
            let (control, store) = (refreshed.clone(), Arc::clone(&target));
            Box::pin(async move { control.refresh(&store).await })
        });
        gateway.refresh_policy = Some(refresh);
        let listed: OnListed = Box::new(move |hash| control.report_listed(hash));
        gateway.on_listed = Some(listed);
    }
    let server = GatewayServer::new(&agent, store, Arc::clone(&pool), gateway)
        .map_err(|error| error.to_string())?;
    Ok((server, pool))
}

/// Resolves on the signals that ask the process to leave.
async fn signalled() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut interrupt), Ok(mut terminate)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn serve(options: HeadlessOptions) -> Result<(), String> {
    let (gateway, pool) = build_headless_gateway(options).await?;
    let transport = stdio(tokio::io::stdin(), tokio::io::stdout());
    gateway.connect(transport.channels);
    tokio::select! {
        () = gateway.closed() => {}
        () = signalled() => {}
    }
    gateway.close().await;
    pool.close().await;
    let _ = tokio::time::timeout(FLUSH_TIMEOUT, transport.writer).await;
    Ok(())
}

/// Runs the gateway until the client closes it.
pub fn run_headless(argv: &[String], env: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    let options = resolve_options(argv, env)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_stack_size(hub_js::JSON_THREAD_STACK)
        .build()
        .map_err(|error| error.to_string())?;
    let outcome = runtime.block_on(serve(options));
    // The thread that reads stdin stays blocked until the process ends.
    runtime.shutdown_background();
    outcome
}
