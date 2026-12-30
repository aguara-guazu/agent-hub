//! JSON-RPC 2.0 messages with the acceptance rules of the SDK schemas.
//!
//! Payloads stay as `JsValue`, so members this crate does not know are forwarded and numbers are
//! written as JavaScript writes them.

use std::fmt;

use hub_js::{JsString, JsValue};

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[derive(Clone, Debug, PartialEq)]
pub enum RequestId {
    Number(f64),
    String(JsString),
}

impl RequestId {
    fn from_value(value: &JsValue) -> Option<Self> {
        match value {
            JsValue::String(text) => Some(Self::String(text.clone())),
            JsValue::Number(number) if is_safe_integer(*number) => Some(Self::Number(*number)),
            _ => None,
        }
    }

    fn to_value(&self) -> JsValue {
        match self {
            Self::Number(number) => JsValue::Number(*number),
            Self::String(text) => JsValue::String(text.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<JsValue>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "MCP error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Request {
        id: RequestId,
        method: String,
        params: Option<JsValue>,
    },
    Notification {
        method: String,
        params: Option<JsValue>,
    },
    Response {
        id: RequestId,
        result: JsValue,
    },
    /// `id` is absent when the peer could not read the request.
    Error {
        id: Option<RequestId>,
        error: RpcError,
    },
}

/// The text is not JSON, or is JSON that is not an accepted message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidMessage {
    Json,
    Shape,
}

impl fmt::Display for InvalidMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Json => "el mensaje no es JSON",
            Self::Shape => "el mensaje no es un mensaje JSON-RPC válido",
        })
    }
}

impl std::error::Error for InvalidMessage {}

fn is_safe_integer(number: f64) -> bool {
    number.fract() == 0.0 && number.abs() <= MAX_SAFE_INTEGER
}

fn text(value: &JsValue) -> Option<String> {
    value.as_str_units().map(JsString::to_string_lossy)
}

/// An object whose `_meta`, when present, is an object.
fn is_envelope(value: &JsValue) -> bool {
    matches!(value, JsValue::Object(_))
        && matches!(value.get("_meta"), None | Some(JsValue::Object(_)))
}

impl Message {
    pub fn parse(line: &str) -> Result<Self, InvalidMessage> {
        let value = hub_js::parse(line).map_err(|_| InvalidMessage::Json)?;
        Self::from_value(value).ok_or(InvalidMessage::Shape)
    }

    /// Envelopes are strict: any member outside their shape rejects the message.
    pub fn from_value(value: JsValue) -> Option<Self> {
        if value.get("jsonrpc").and_then(text)? != "2.0" {
            return None;
        }
        let JsValue::Object(entries) = value else {
            return None;
        };
        let (mut id, mut method, mut params, mut result, mut error) =
            (None, None, None, None, None);
        for (key, value) in entries {
            match key.to_string_lossy().as_str() {
                "jsonrpc" => {}
                "id" => id = Some(RequestId::from_value(&value)?),
                "method" => method = Some(text(&value)?),
                "params" => params = Some(value),
                "result" => result = Some(value),
                "error" => error = Some(value),
                _ => return None,
            }
        }
        match (method, result, error) {
            (Some(method), None, None) => {
                if params.as_ref().is_some_and(|params| !is_envelope(params)) {
                    return None;
                }
                Some(match id {
                    Some(id) => Self::Request { id, method, params },
                    None => Self::Notification { method, params },
                })
            }
            (None, Some(result), None) if params.is_none() && is_envelope(&result) => {
                Some(Self::Response { id: id?, result })
            }
            (None, None, Some(error)) if params.is_none() => {
                let code = match error.get("code")? {
                    JsValue::Number(code) if is_safe_integer(*code) => {
                        hub_js::format_number(*code).parse().ok()?
                    }
                    _ => return None,
                };
                Some(Self::Error {
                    id,
                    error: RpcError {
                        code,
                        message: error.get("message").and_then(text)?,
                        data: error.get("data").cloned(),
                    },
                })
            }
            _ => None,
        }
    }

    /// The members in the order the SDK writes them.
    pub fn to_value(&self) -> JsValue {
        let mut entries: Vec<(&str, JsValue)> = Vec::with_capacity(4);
        let string = |text: &str| JsValue::String(text.into());
        let version = ("jsonrpc", string("2.0"));
        match self {
            Self::Request { id, method, params } => {
                entries.push(("method", string(method)));
                if let Some(params) = params {
                    entries.push(("params", params.clone()));
                }
                entries.push(version);
                entries.push(("id", id.to_value()));
            }
            Self::Notification { method, params } => {
                entries.push(("method", string(method)));
                if let Some(params) = params {
                    entries.push(("params", params.clone()));
                }
                entries.push(version);
            }
            Self::Response { id, result } => {
                entries.push(("result", result.clone()));
                entries.push(version);
                entries.push(("id", id.to_value()));
            }
            Self::Error { id, error } => {
                entries.push(version);
                if let Some(id) = id {
                    entries.push(("id", id.to_value()));
                }
                let mut body = vec![
                    ("code".into(), JsValue::Number(error.code as f64)),
                    ("message".into(), string(&error.message)),
                ];
                if let Some(data) = &error.data {
                    body.push(("data".into(), data.clone()));
                }
                entries.push(("error", JsValue::Object(body)));
            }
        }
        JsValue::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }

    pub fn serialize(&self) -> String {
        hub_js::stringify(&self.to_value())
    }
}

#[cfg(test)]
mod tests;
