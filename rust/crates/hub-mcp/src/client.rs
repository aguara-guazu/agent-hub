//! The client the gateway uses against an upstream server, as `client/index.js`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hub_js::JsValue;

use crate::jsonrpc::RpcError;
use crate::peer::{Channels, Handler, Peer, object};
use crate::protocol::{LATEST_PROTOCOL_VERSION, error_code, is_supported};
use crate::shapes;

#[derive(Debug)]
pub enum ClientError {
    /// The server answered an error, the request timed out or the connection closed.
    Rpc(RpcError),
    UnsupportedProtocol(String),
    /// The result does not satisfy the SDK schema of the method.
    InvalidResult(&'static str),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(error) => error.fmt(formatter),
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

impl From<RpcError> for ClientError {
    fn from(error: RpcError) -> Self {
        Self::Rpc(error)
    }
}

/// What `tools/list` said about a tool that constrains its later calls.
#[derive(Default)]
struct ToolRules {
    task_required: HashSet<String>,
    output_schemas: HashMap<String, JsValue>,
}

pub struct Client {
    peer: Peer,
    rules: Mutex<ToolRules>,
}

fn string(text: &str) -> JsValue {
    JsValue::String(text.into())
}

impl Client {
    /// Initializes the session. A failure closes the connection.
    pub async fn connect(
        channels: Channels,
        name: &str,
        version: &str,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let handler: Arc<dyn Handler> = Arc::new(());
        let client = Self {
            peer: Peer::start(channels, handler),
            rules: Mutex::default(),
        };
        match client.initialize(name, version, timeout).await {
            Ok(()) => Ok(client),
            Err(error) => {
                client.peer.close();
                Err(error)
            }
        }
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
        let result = self.peer.request("tools/list", None, timeout).await?;
        let result =
            shapes::list_tools_result(&result).ok_or(ClientError::InvalidResult("tools/list"))?;
        let Some(JsValue::Array(tools)) = result.get("tools") else {
            return Err(ClientError::InvalidResult("tools/list"));
        };
        let mut rules = ToolRules::default();
        for tool in tools {
            let Some(name) = tool.get("name").and_then(JsValue::as_str_units) else {
                continue;
            };
            let name = name.to_string_lossy();
            if let Some(schema) = tool.get("outputSchema") {
                rules.output_schemas.insert(name.clone(), schema.clone());
            }
            let support = tool.get("execution").and_then(|x| x.get("taskSupport"));
            if support == Some(&string("required")) {
                rules.task_required.insert(name);
            }
        }
        *self.rules.lock().unwrap_or_else(PoisonError::into_inner) = rules;
        Ok(tools.clone())
    }

    /// Calls a tool. A tool that declared `outputSchema` must answer `structuredContent` unless
    /// the result is an error; its contents are not validated against the schema.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: JsValue,
        meta: Option<JsValue>,
        timeout: Duration,
    ) -> Result<JsValue, ClientError> {
        let declares_output = {
            let rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
            if rules.task_required.contains(name) {
                return Err(RpcError::new(
                    error_code::INVALID_REQUEST,
                    format!("Tool \"{name}\" requires task-based execution. Use client.experimental.tasks.callToolStream() instead."),
                )
                .into());
            }
            rules.output_schemas.contains_key(name)
        };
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
        let result =
            shapes::call_tool_result(&result).ok_or(ClientError::InvalidResult("tools/call"))?;
        if declares_output
            && result.get("structuredContent").is_none()
            && result.get("isError") != Some(&JsValue::Bool(true))
        {
            return Err(RpcError::new(
                error_code::INVALID_REQUEST,
                format!("Tool {name} has an output schema but did not return structured content"),
            )
            .into());
        }
        Ok(result)
    }

    pub fn is_closed(&self) -> bool {
        self.peer.is_closed()
    }

    pub fn close(&self) {
        self.peer.close();
    }
}
