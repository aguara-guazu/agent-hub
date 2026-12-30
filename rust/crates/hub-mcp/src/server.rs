//! A tools server over one session, as `server/index.js`.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hub_js::JsValue;

use crate::jsonrpc::RpcError;
use crate::peer::{Handler, HandlerFuture, Peer, RequestError, object};
use crate::protocol::{error_code, negotiate};
use crate::shapes;
use crate::transport::Channels;

/// The tools a server exposes.
pub trait Tools: Send + Sync + 'static {
    /// The result of `tools/list`: an object with `tools`.
    fn list(&self) -> HandlerFuture;

    /// `params` of a `tools/call`, with a string `name`. The result must satisfy the SDK schema.
    fn call(&self, params: JsValue) -> HandlerFuture;
}

pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub instructions: Option<String>,
    /// Whether it promises `notifications/tools/list_changed`.
    pub announces_changes: bool,
}

#[derive(Default)]
struct Session {
    /// Capabilities the client declared in `initialize`.
    client_capabilities: Mutex<Option<JsValue>>,
    /// `clientInfo.name` of `initialize`.
    client_name: Mutex<Option<String>>,
}

pub(crate) struct Dispatch {
    info: ServerInfo,
    tools: Arc<dyn Tools>,
    session: Arc<Session>,
}

fn string(text: &str) -> JsValue {
    JsValue::String(text.into())
}

fn ready(outcome: Result<JsValue, RpcError>) -> HandlerFuture {
    Box::pin(async move { outcome })
}

fn invalid_request(method: &str) -> HandlerFuture {
    ready(Err(RpcError::new(
        error_code::INTERNAL_ERROR,
        format!("Invalid {method} request"),
    )))
}

fn is_string(value: Option<&JsValue>) -> bool {
    matches!(value, Some(JsValue::String(_)))
}

fn is_object(value: Option<&JsValue>) -> bool {
    matches!(value, Some(JsValue::Object(_)))
}

impl Dispatch {
    /// A dispatcher for a server that lives for one request.
    pub(crate) fn stateless(info: ServerInfo, tools: Arc<dyn Tools>) -> Self {
        Self {
            info,
            tools,
            session: Arc::default(),
        }
    }

    fn initialize(&self, params: Option<JsValue>) -> HandlerFuture {
        let params = params.unwrap_or(JsValue::Null);
        let client = params.get("clientInfo");
        let requested = params
            .get("protocolVersion")
            .and_then(JsValue::as_str_units);
        let (Some(requested), Some(capabilities)) = (requested, params.get("capabilities")) else {
            return invalid_request("initialize");
        };
        if !is_object(Some(capabilities))
            || !is_string(client.and_then(|client| client.get("name")))
            || !is_string(client.and_then(|client| client.get("version")))
        {
            return invalid_request("initialize");
        }
        *self
            .session
            .client_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = client
            .and_then(|client| client.get("name"))
            .and_then(JsValue::as_str_units)
            .map(hub_js::JsString::to_string_lossy);
        *self
            .session
            .client_capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(capabilities.clone());
        let tools = match self.info.announces_changes {
            true => object([("listChanged", JsValue::Bool(true))]),
            false => object([]),
        };
        let mut result = vec![
            (
                "protocolVersion".into(),
                string(negotiate(&requested.to_string_lossy())),
            ),
            ("capabilities".into(), object([("tools", tools)])),
            (
                "serverInfo".into(),
                object([
                    ("name", string(&self.info.name)),
                    ("version", string(&self.info.version)),
                ]),
            ),
        ];
        if let Some(instructions) = self.info.instructions.as_deref().filter(|x| !x.is_empty()) {
            result.push(("instructions".into(), string(instructions)));
        }
        ready(Ok(JsValue::Object(result)))
    }
}

/// A well formed request to run as a task, which this server does not declare.
fn asks_for_task(params: Option<&JsValue>) -> bool {
    params
        .and_then(|params| params.get("task"))
        .is_some_and(|task| {
            matches!(task, JsValue::Object(_))
                && match task.get("ttl") {
                    None => true,
                    Some(JsValue::Number(ttl)) => ttl.is_finite(),
                    Some(_) => false,
                }
        })
}

impl Handler for Dispatch {
    fn request(&self, method: &str, params: Option<JsValue>) -> Option<HandlerFuture> {
        let handled = matches!(method, "initialize" | "ping" | "tools/list" | "tools/call");
        if handled && asks_for_task(params.as_ref()) {
            return Some(ready(Err(RpcError::new(
                error_code::INTERNAL_ERROR,
                format!("Server does not support task creation (required for {method})"),
            ))));
        }
        match method {
            "initialize" => Some(self.initialize(params)),
            "tools/list" => Some(self.tools.list()),
            "tools/call" => {
                let params = params.unwrap_or(JsValue::Null);
                let arguments = params.get("arguments");
                if !is_string(params.get("name"))
                    || (arguments.is_some() && !is_object(arguments))
                    || params.get("task").is_some()
                {
                    return Some(invalid_request("tools/call"));
                }
                let work = self.tools.call(params);
                Some(Box::pin(async move {
                    shapes::call_tool_result(&work.await?).ok_or_else(|| {
                        RpcError::new(error_code::INVALID_PARAMS, "Invalid tools/call result")
                    })
                }))
            }
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct Server {
    peer: Peer,
    session: Arc<Session>,
}

impl Server {
    /// Starts answering on `channels`. Must be called inside a tokio runtime.
    pub fn start(channels: Channels, info: ServerInfo, tools: Arc<dyn Tools>) -> Self {
        let session: Arc<Session> = Arc::default();
        let dispatch = Dispatch {
            info,
            tools,
            session: Arc::clone(&session),
        };
        Self {
            peer: Peer::start(channels, Arc::new(dispatch)),
            session,
        }
    }

    /// The name the client declared in `initialize`.
    pub fn client_name(&self) -> Option<String> {
        self.session
            .client_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn client_has_roots(&self) -> bool {
        self.session
            .client_capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|capabilities| capabilities.get("roots").is_some())
    }

    /// The `uri` of each root the client declares.
    pub async fn list_roots(&self, timeout: Duration) -> Result<Vec<String>, RequestError> {
        let result = self.peer.request("roots/list", None, timeout).await?;
        let result = shapes::list_roots_result(&result).ok_or_else(|| {
            RpcError::new(error_code::INVALID_PARAMS, "Invalid roots/list result")
        })?;
        let Some(JsValue::Array(roots)) = result.get("roots") else {
            return Ok(Vec::new());
        };
        Ok(roots
            .iter()
            .filter_map(|root| root.get("uri").and_then(JsValue::as_str_units))
            .map(|uri| uri.to_string_lossy())
            .collect())
    }

    pub async fn tool_list_changed(&self) -> Result<(), RpcError> {
        self.peer
            .notify("notifications/tools/list_changed", None)
            .await
    }

    pub async fn closed(&self) {
        self.peer.closed().await;
    }

    pub fn close(&self) {
        self.peer.close();
    }
}
