//! Asks a server for its tools, as a client would.

use std::io::ErrorKind;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hub_contracts::core::Transport;
use hub_contracts::memory::trimmed;
use hub_gateway::reach::{self, Accounts, Unreachable};
use hub_gateway::secrets::SecretResolver;
use hub_gateway::spec::UpstreamSpec;
use hub_mcp::child::{ChildServer, Errors};
use hub_mcp::client::{Client, ClientError};
use hub_mcp::oauth::{AUTHORIZATION_REQUIRED_MESSAGE, OAuthStore};
use hub_mcp::transport::Channels;
use hub_memory::data::{object, string, truthy};
use hub_memory::redact;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;

use super::reconcile::Discovered;
use crate::store::Server;

/// The person waits for the answer.
const LIMIT: Duration = Duration::from_secs(10);
/// The one that ends first is `LIMIT`, that covers everything.
const PER_REQUEST: Duration = Duration::from_secs(60);
/// A server that never ends its list.
const PAGES: usize = 20;
/// How long the errors of a process that ended may take to be read.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// Bytes kept of what a process writes in its errors.
const TAIL: usize = 16 * 1024;

/// What it takes to reach a server.
pub struct Prober {
    pub accounts: OAuthStore,
    pub redirect_url: String,
    pub secrets: Arc<SecretResolver>,
}

/// The end of what a process wrote in its errors.
struct Tail {
    kept: Arc<Mutex<Vec<u8>>>,
    reader: JoinHandle<()>,
}

impl Tail {
    fn of(mut errors: impl AsyncRead + Unpin + Send + 'static) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let tail = kept.clone();
        let reader = tokio::spawn(async move {
            let mut chunk = [0; 4096];
            while let Ok(read @ 1..) = errors.read(&mut chunk).await {
                let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                tail.extend(chunk.iter().take(read));
                let extra = tail.len().saturating_sub(TAIL);
                tail.drain(..extra);
            }
        });
        Self { kept, reader }
    }

    async fn text(mut self, ended: bool) -> String {
        if ended {
            let _ = tokio::time::timeout(LAST_WORDS, &mut self.reader).await;
        }
        self.reader.abort();
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&kept).into_owned()
    }
}

/// Closed even when the time runs out in the middle of a request.
struct Asked(Client);

impl Drop for Asked {
    fn drop(&mut self) {
        self.0.close();
    }
}

async fn list(channels: Channels) -> Result<Vec<Discovered>, ClientError> {
    let client = Client::connect(channels, "agenthub-probe", "0.2.0", PER_REQUEST).await?;
    let client = Asked(client);
    let (mut tools, mut cursor) = (Vec::new(), None);
    for _ in 0..PAGES {
        let (page, next) = client.0.tools_page(cursor, PER_REQUEST).await?;
        tools.extend(page.iter().map(|tool| {
            let text = |key: &str| string(tool.get(key)).unwrap_or_default();
            Discovered {
                name: text("name"),
                title: text("title"),
                description: text("description"),
                input_schema: tool.get("inputSchema").cloned().unwrap_or(object([])),
            }
        }));
        cursor = next.filter(|next| truthy(Some(next)));
        if cursor.is_none() {
            break;
        }
    }
    Ok(tools)
}

pub(crate) fn spec(server: &Server) -> UpstreamSpec {
    UpstreamSpec::from_snapshot(&json!({
        "id": server.id,
        "slug": server.slug,
        "transport": server.transport.as_str(),
        "auth": server.auth.as_str(),
        "command": server.command,
        "args": server.args.to_serde(),
        "env": server.env.to_serde(),
        "cwd": server.cwd,
        "url": server.url,
        "headers": server.headers.to_serde(),
        "secret_refs": server.secret_refs.to_serde(),
    }))
}

fn unreachable(server: &Server, error: &Unreachable) -> String {
    let missing = || format!("no se encontro el comando '{}'", server.command);
    match error {
        Unreachable::Secret(error) => format!("SecretError: {error}"),
        Unreachable::Start(error) => match error.kind() {
            ErrorKind::NotFound => missing(),
            // What Windows says of a working directory that is not there.
            ErrorKind::NotADirectory if cfg!(windows) => missing(),
            ErrorKind::PermissionDenied => {
                format!("sin permiso para ejecutar '{}'", server.command)
            }
            _ => format!("Error: spawn {} {error}", server.command),
        },
        Unreachable::InvalidUrl => "TypeError: Invalid URL".to_owned(),
        Unreachable::NoHttpClient => "Error: no se pudo preparar el cliente HTTP".to_owned(),
        Unreachable::NoAccounts => "no hay almacén OAuth configurado para este core".to_owned(),
        Unreachable::Unauthorized => AUTHORIZATION_REQUIRED_MESSAGE.to_owned(),
        Unreachable::Account(error) => format!("Error: {error}"),
        Unreachable::Header(error) => format!("TypeError: {error}"),
    }
}

fn described(error: &ClientError) -> String {
    let message = error.to_string();
    if message.contains(AUTHORIZATION_REQUIRED_MESSAGE) {
        return AUTHORIZATION_REQUIRED_MESSAGE.to_owned();
    }
    let kind = match error {
        ClientError::Rpc(_) => "McpError",
        ClientError::Transport(error) if error.status.is_some() => "StreamableHTTPError",
        ClientError::Transport(_) if message.starts_with("fetch failed") => "TypeError",
        _ => "Error",
    };
    match trimmed(&message) {
        "" => kind.to_owned(),
        message => format!("{kind}: {message}"),
    }
}

fn last(text: &str, units: usize) -> String {
    let all: Vec<u16> = text.encode_utf16().collect();
    let from = all.len().saturating_sub(units);
    String::from_utf16_lossy(all.get(from..).unwrap_or_default())
}

/// What the process said before it failed is often the only clue: a missing key, a version.
fn with_last_words(error: String, said: &str) -> String {
    let said = redact::report(&last(said, 4000), None);
    let lines: Vec<&str> = said
        .lines()
        .map(trimmed)
        .filter(|line| !line.is_empty())
        .collect();
    let lines = lines.get(lines.len().saturating_sub(3)..);
    let said = lines.unwrap_or_default().join(" | ");
    match said.is_empty() {
        true => error,
        false => format!("{error} (stderr del server: {})", last(&said, 600)),
    }
}

impl Prober {
    /// The tools of `server`, or why it does not answer in words of the person.
    pub async fn ask(&self, server: &Server) -> Result<Vec<Discovered>, String> {
        let (channels, child) = self.reach(server).await?;
        self.listed(channels, child).await
    }

    async fn reach(&self, server: &Server) -> Result<(Channels, Option<ChildServer>), String> {
        let spec = spec(server);
        if server.transport == Transport::Stdio {
            if trimmed(&server.command).is_empty() {
                return Err("el server stdio no tiene comando configurado".to_owned());
            }
            let secrets = self.secrets.clone();
            let start = move || reach::start(&spec, &secrets, Errors::Kept);
            let started = tokio::task::spawn_blocking(start).await;
            let started = started.map_err(|_| "Error: no se pudo iniciar el server".to_owned())?;
            let (channels, child) = started.map_err(|error| unreachable(server, &error))?;
            return Ok((channels, Some(child)));
        }
        if trimmed(&server.url).is_empty() {
            return Err("el server http no tiene URL configurada".to_owned());
        }
        let (secrets, store) = (self.secrets.clone(), self.accounts.clone());
        let redirect_url = self.redirect_url.clone();
        let prepare = move || {
            let accounts = Accounts {
                store: Some(&store),
                redirect_url: &redirect_url,
            };
            reach::remote(&spec, &secrets, accounts, None)
        };
        let prepared = tokio::task::spawn_blocking(prepare).await;
        let prepared = prepared.map_err(|_| "Error: no se pudo iniciar el server".to_owned())?;
        let channels = prepared.map_err(|error| unreachable(server, &error))?;
        Ok((channels, None))
    }

    async fn listed(
        &self,
        channels: Channels,
        mut child: Option<ChildServer>,
    ) -> Result<Vec<Discovered>, String> {
        let errors = child.as_mut().and_then(ChildServer::errors).map(Tail::of);
        let listed = match tokio::time::timeout(LIMIT, list(channels)).await {
            Ok(Ok(tools)) => Ok(tools),
            Ok(Err(error)) => Err((described(&error), true)),
            Err(_) => {
                let limit = LIMIT.as_secs();
                let error = format!("Error: el sondeo supero el limite de {limit} segundos");
                Err((error, false))
            }
        };
        let answer = match (listed, errors) {
            (Ok(tools), _) => Ok(tools),
            (Err((error, ended)), Some(errors)) => {
                Err(with_last_words(error, &errors.text(ended).await))
            }
            (Err((error, _)), None) => Err(error),
        };
        if let Some(child) = child {
            child.close().await;
        }
        answer
    }
}
