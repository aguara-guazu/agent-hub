//! The client the gateway uses against an upstream server, as `client/index.js`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hub_js::JsValue;

use crate::jsonrpc::RpcError;
use crate::peer::{Handler, Peer, RequestError, object};
use crate::protocol::{LATEST_PROTOCOL_VERSION, error_code, is_supported};
use crate::shapes;
use crate::transport::{Channels, TransportError};

#[derive(Debug)]
pub enum ClientError {
    /// The server answered an error, the request timed out or the connection closed.
    Rpc(RpcError),
    Transport(TransportError),
    UnsupportedProtocol(String),
    /// The result does not satisfy the SDK schema of the method.
    InvalidResult(&'static str),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(error) => error.fmt(formatter),
            Self::Transport(error) => error.fmt(formatter),
            Self::UnsupportedProtocol(version) => {
                write!(
                    formatter,
                    "Server's protocol version is not supported: {version}"
                )
            }
            Self::InvalidResult(method) => {
                write!(formatter, "Invalid result for {method}")
            }
        }
    }
}

impl std::error::Error for ClientError {}

impl From<RequestError> for ClientError {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Rpc(error) => Self::Rpc(error),
            RequestError::Transport(error) => Self::Transport(error),
        }
    }
}

impl From<RpcError> for ClientError {
    fn from(error: RpcError) -> Self {
        Self::Rpc(error)
    }
}

pub struct Client {
    peer: Peer,
    /// Tools that `tools/list` marked as runnable only through tasks.
    task_required: Mutex<HashSet<String>>,
}

fn string(text: &str) -> JsValue {
    JsValue::String(text.into())
}

/// The connection of a session that did not begin yet.
struct Unfinished<'a>(Option<&'a Peer>);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some(peer) = self.0 {
            peer.close();
        }
    }
}

impl Client {
    /// Initializes the session. A failure closes the connection, and so does whoever stops waiting.
    pub async fn connect(
        channels: Channels,
        name: &str,
        version: &str,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let handler: Arc<dyn Handler> = Arc::new(());
        let client = Self {
            peer: Peer::start(channels, handler),
            task_required: Mutex::default(),
        };
        let mut unfinished = Unfinished(Some(&client.peer));
        client.initialize(name, version, timeout).await?;
        unfinished.0 = None;
        drop(unfinished);
        Ok(client)
    }

    async fn initialize(
        &self,
        name: &str,
        version: &str,
        timeout: Duration,
    ) -> Result<(), ClientError> {
        let params = object([
            ("protocolVersion", string(LATEST_PROTOCOL_VERSION)),
            ("capabilities", object([])),
            (
                "clientInfo",
                object([("name", string(name)), ("version", string(version))]),
            ),
        ]);
        let result = self
            .peer
            .request("initialize", Some(params), timeout)
            .await?;
        let result =
            shapes::initialize_result(&result).ok_or(ClientError::InvalidResult("initialize"))?;
        let negotiated = result
            .get("protocolVersion")
            .and_then(JsValue::as_str_units)
            .map(|text| text.to_string_lossy())
            .unwrap_or_default();
        if !is_supported(&negotiated) {
            return Err(ClientError::UnsupportedProtocol(negotiated));
        }
        self.peer.notify("notifications/initialized", None).await?;
        Ok(())
    }

    /// The tools of the first page, which is all the gateway reads.
    pub async fn list_tools(&self, timeout: Duration) -> Result<Vec<JsValue>, ClientError> {
        Ok(self.tools_page(None, timeout).await?.0)
    }

    /// The tools of a page, and the cursor of the next one.
    pub async fn tools_page(
        &self,
        cursor: Option<JsValue>,
        timeout: Duration,
    ) -> Result<(Vec<JsValue>, Option<JsValue>), ClientError> {
        let params = cursor.map(|cursor| object([("cursor", cursor)]));
        let result = self.peer.request("tools/list", params, timeout).await?;
        let result =
            shapes::list_tools_result(&result).ok_or(ClientError::InvalidResult("tools/list"))?;
        let Some(JsValue::Array(tools)) = result.get("tools") else {
            return Err(ClientError::InvalidResult("tools/list"));
        };
        let required = tools
            .iter()
            .filter(|tool| {
                let support = tool.get("execution").and_then(|x| x.get("taskSupport"));
                support == Some(&string("required"))
            })
            .filter_map(|tool| tool.get("name").and_then(JsValue::as_str_units))
            .map(|name| name.to_string_lossy())
            .collect();
        *self
            .task_required
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = required;
        Ok((tools.clone(), result.get("nextCursor").cloned()))
    }

    /// Calls a tool. `outputSchema` is not enforced: the tool has already run, and rejecting its
    /// result would invite the caller to run it again.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: JsValue,
        meta: Option<JsValue>,
        timeout: Duration,
    ) -> Result<JsValue, ClientError> {
        let task_required = self
            .task_required
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(name);
        if task_required {
            return Err(RpcError::new(
                error_code::INVALID_REQUEST,
                format!("Tool \"{name}\" requires task-based execution. Use client.experimental.tasks.callToolStream() instead."),
            )
            .into());
        }
        let mut params = vec![
            ("name".into(), string(name)),
            ("arguments".into(), arguments),
        ];
        if let Some(meta) = meta {
            params.push(("_meta".into(), meta));
        }
        let result = self
            .peer
            .request("tools/call", Some(JsValue::Object(params)), timeout)
            .await?;
        shapes::call_tool_result(&result).ok_or(ClientError::InvalidResult("tools/call"))
    }

    pub fn is_closed(&self) -> bool {
        self.peer.is_closed()
    }

    pub fn close(&self) {
        self.peer.close();
    }
}
