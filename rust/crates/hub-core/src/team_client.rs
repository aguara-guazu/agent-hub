//! The private tools server of one turn of an assistant. It forwards the `team` tool to the
//! loopback address of its grant file, with the bearer that only that file holds.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use hub_js::{JsValue, parse, stringify};
use hub_mcp::peer::HandlerFuture;
use hub_mcp::server::{Server, ServerInfo, Tools};
use hub_mcp::stdio::stdio;
use serde_json::{Value, json};
use url::Url;

/// The first argument with which this program is the team server of a turn.
pub const COMMAND: &str = "team-client";

const OPERATIONS: [&str; 10] = [
    "list", "catalog", "prepare", "launch", "status", "read", "message", "control", "answer",
    "close",
];
const DESCRIPTION: &str = "Coordinate the resident’s Hub team in its current project. List existing plans, get the catalog, prepare and launch, inspect reports and questions, read or reply to threads, control, answer or close.";
const NO_GRANT: &str = "Falta el archivo de autorización.";
const NO_TURN: &str = "No hay un turno local de equipos disponible.";
const UNKNOWN: &str = "Herramienta desconocida.";
const UNREACHABLE: &str = "fetch failed";

struct Team {
    grant: Option<PathBuf>,
}

impl Team {
    /// The address and the bearer of the turn, only for a plain loopback address of the route.
    async fn granted(&self) -> Result<(Url, String), String> {
        let path = self.grant.as_ref().ok_or(NO_GRANT)?;
        let text = tokio::fs::read_to_string(path).await;
        let text = text.map_err(|error| error.to_string())?;
        let grant: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        let address = grant["AGENTHUB_RESIDENT_TEAM_URL"]
            .as_str()
            .unwrap_or_default();
        let url = Url::parse(address).map_err(|_| "Invalid URL")?;
        let token = grant["AGENTHUB_RESIDENT_TEAM_TOKEN"].as_str();
        let loopback = url
            .host_str()
            .is_some_and(|host| ["localhost", "127.0.0.1", "[::1]"].contains(&host));
        let plain = url.scheme() == "http"
            && url.path() == "/api/assistants/teams/call"
            && url.username().is_empty()
            && url.password().is_none_or(str::is_empty)
            && url.query().is_none_or(str::is_empty)
            && url.fragment().is_none_or(str::is_empty);
        match token.filter(|token| !token.is_empty()) {
            Some(token) if loopback && plain => Ok((url, token.to_owned())),
            _ => Err(NO_TURN.to_owned()),
        }
    }

    async fn call(&self, input: Option<&JsValue>) -> Result<String, String> {
        let (url, token) = self.granted().await?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| UNREACHABLE)?;
        let mut request = client
            .post(url)
            .bearer_auth(token)
            .header("content-type", "application/json");
        if let Some(input) = input {
            request = request.body(stringify(input));
        }
        let response = request.send().await.map_err(|_| UNREACHABLE)?;
        let status = response.status();
        if status.is_redirection() {
            return Err(UNREACHABLE.to_owned());
        }
        let body = response.text().await.map_err(|_| UNREACHABLE)?;
        let data = parse(&body).map_err(|error| error.to_string())?;
        if status.is_success() {
            return Ok(stringify(&data));
        }
        let told = ["detail", "message"]
            .into_iter()
            .filter_map(|key| data.get(key))
            .find(|value| !matches!(value, JsValue::Null));
        Err(match told {
            Some(JsValue::String(text)) => text.to_string_lossy(),
            Some(value) => stringify(value),
            None => format!("Error del Hub {}", status.as_u16()),
        })
    }
}

fn answer(text: &str, failed: bool) -> JsValue {
    let mut result = json!({ "content": [{ "type": "text", "text": text }] });
    if failed {
        result["isError"] = Value::Bool(true);
    }
    JsValue::from(&result)
}

struct Served(Arc<Team>);

impl Tools for Served {
    fn list(&self) -> HandlerFuture {
        let tools = json!({ "tools": [{
            "name": "team",
            "description": DESCRIPTION,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operation": { "type": "string", "enum": OPERATIONS },
                    "input": { "type": "object", "additionalProperties": true },
                },
                "required": ["operation"],
                "additionalProperties": false,
            },
        }] });
        Box::pin(async move { Ok(JsValue::from(&tools)) })
    }

    fn call(&self, params: JsValue) -> HandlerFuture {
        let team = self.0.clone();
        Box::pin(async move {
            let name = params.get("name").and_then(JsValue::as_str_units);
            let outcome = if name.is_some_and(|name| name.to_string_lossy() == "team") {
                team.call(params.get("arguments")).await
            } else {
                Err(UNKNOWN.to_owned())
            };
            Ok(match outcome {
                Ok(text) => answer(&text, false),
                Err(text) => answer(&text, true),
            })
        })
    }
}

/// Serves the tool on the standard streams until the input ends. `arguments` are the ones that
/// follow [`COMMAND`].
pub fn run(arguments: impl Iterator<Item = OsString>) -> ExitCode {
    let mut arguments = arguments.skip_while(|argument| argument != "--grant-file");
    let grant = arguments.nth(1).map(PathBuf::from);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        return ExitCode::FAILURE;
    };
    runtime.block_on(async {
        let transport = stdio(tokio::io::stdin(), tokio::io::stdout());
        let info = ServerInfo {
            name: "resident_team".to_owned(),
            version: "1.0.0".to_owned(),
            instructions: None,
            announces_changes: false,
        };
        let team = Arc::new(Team { grant });
        let server = Server::start(transport.channels, info, Arc::new(Served(team)));
        server.closed().await;
        server.close();
        drop(server);
        // What was queued is written before the process ends.
        let _ = transport.writer.await;
    });
    // A pending read of the input does not hold the end of the process.
    runtime.shutdown_background();
    ExitCode::SUCCESS
}
