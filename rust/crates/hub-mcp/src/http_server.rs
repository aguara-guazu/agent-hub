//! The streamable HTTP server side without sessions and with JSON responses, as
//! `server/webStandardStreamableHttp.js` with `enableJsonResponse`. The caller owns the socket,
//! authentication and body limit; dropping the future cancels the calls.

use std::sync::Arc;

use hub_js::JsValue;

use crate::jsonrpc::{Message, RequestId, RpcError};
use crate::peer::{Handler as _, object};
use crate::protocol::{error_code, is_supported};
use crate::server::{Dispatch, ServerInfo, Tools};

const SERVER_ERROR: i64 = -32000;
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;

pub struct HttpRequest<'a> {
    pub method: &'a str,
    pub accept: Option<&'a str>,
    pub content_type: Option<&'a str>,
    pub protocol_version: Option<&'a str>,
    pub body: Option<JsValue>,
}

#[derive(Debug, PartialEq)]
pub enum HttpResponse {
    Complete {
        status: u16,
        headers: Vec<(&'static str, &'static str)>,
        body: Option<String>,
    },
    /// The stream of server messages: nothing is ever sent without a session. Answer 200 with
    /// these headers and hold the connection open.
    EventStream {
        headers: Vec<(&'static str, &'static str)>,
    },
}

const JSON: (&str, &str) = ("content-type", "application/json");

fn complete(status: u16, body: Option<String>) -> HttpResponse {
    let headers = if body.is_some() {
        vec![JSON]
    } else {
        Vec::new()
    };
    HttpResponse::Complete {
        status,
        headers,
        body,
    }
}

fn refusal(status: u16, code: i64, message: &str) -> HttpResponse {
    let error = object([
        ("code", JsValue::Number(code as f64)),
        ("message", JsValue::String(message.into())),
    ]);
    let body = object([
        ("jsonrpc", JsValue::String("2.0".into())),
        ("error", error),
        ("id", JsValue::Null),
    ]);
    complete(status, Some(hub_js::stringify(&body)))
}

fn media_type_is_json(header: Option<&str>) -> bool {
    header
        .and_then(|header| header.split(';').next())
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/json"))
}

fn unsupported_version(version: Option<&str>) -> Option<HttpResponse> {
    let version = version.filter(|version| !is_supported(version))?;
    Some(refusal(
        400,
        SERVER_ERROR,
        &format!(
            "Bad Request: Unsupported protocol version: {version} (supported versions: {})",
            crate::protocol::SUPPORTED_PROTOCOL_VERSIONS.join(", ")
        ),
    ))
}

pub async fn handle(
    info: ServerInfo,
    tools: Arc<dyn Tools>,
    request: HttpRequest<'_>,
) -> HttpResponse {
    match request.method {
        "POST" => post(Dispatch::stateless(info, tools), request).await,
        "GET" => {
            if !request
                .accept
                .is_some_and(|accept| accept.contains("text/event-stream"))
            {
                return refusal(
                    406,
                    SERVER_ERROR,
                    "Not Acceptable: Client must accept text/event-stream",
                );
            }
            unsupported_version(request.protocol_version).unwrap_or(HttpResponse::EventStream {
                headers: vec![
                    ("content-type", "text/event-stream"),
                    ("cache-control", "no-cache, no-transform"),
                    ("connection", "keep-alive"),
                    ("x-accel-buffering", "no"),
                ],
            })
        }
        "DELETE" => {
            unsupported_version(request.protocol_version).unwrap_or_else(|| complete(200, None))
        }
        _ => {
            let mut response = refusal(405, SERVER_ERROR, "Method not allowed.");
            if let HttpResponse::Complete { headers, .. } = &mut response {
                headers.insert(0, ("allow", "GET, POST, DELETE"));
            }
            response
        }
    }
}

async fn post(dispatch: Dispatch, request: HttpRequest<'_>) -> HttpResponse {
    let accept = request.accept.unwrap_or_default();
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        return refusal(
            406,
            SERVER_ERROR,
            "Not Acceptable: Client must accept both application/json and text/event-stream",
        );
    }
    if !media_type_is_json(request.content_type) {
        return refusal(
            415,
            SERVER_ERROR,
            "Unsupported Media Type: Content-Type must be application/json",
        );
    }
    let Some(body) = request.body else {
        return refusal(400, PARSE_ERROR, "Parse error: Invalid JSON");
    };
    let values = match body {
        JsValue::Array(values) => values,
        value => vec![value],
    };
    let Some(messages) = values
        .into_iter()
        .map(Message::from_value)
        .collect::<Option<Vec<_>>>()
    else {
        return refusal(400, PARSE_ERROR, "Parse error: Invalid JSON-RPC message");
    };
    let initialization = messages.iter().any(
        |message| matches!(message, Message::Request { method, .. } if method == "initialize"),
    );
    if initialization && messages.len() > 1 {
        return refusal(
            400,
            INVALID_REQUEST,
            "Invalid Request: Only one initialization request is allowed",
        );
    }
    if !initialization && let Some(refused) = unsupported_version(request.protocol_version) {
        return refused;
    }

    let mut calls = tokio::task::JoinSet::new();
    let mut ids: Vec<RequestId> = Vec::new();
    for message in messages {
        let Message::Request { id, method, params } = message else {
            continue;
        };
        let at = ids.len();
        ids.push(id);
        let ping = method == "ping";
        let work = dispatch.request(&method, params);
        calls.spawn(async move {
            let outcome = match work {
                Some(work) => work.await,
                None if ping => Ok(JsValue::Object(Vec::new())),
                None => Err(RpcError::new(
                    error_code::METHOD_NOT_FOUND,
                    "Method not found",
                )),
            };
            (at, outcome)
        });
    }
    if ids.is_empty() {
        return complete(202, None);
    }
    let mut responses: Vec<Option<JsValue>> = vec![None; ids.len()];
    while let Some(finished) = calls.join_next().await {
        // A panic in a tool leaves its slot empty.
        let Ok((at, outcome)) = finished else {
            continue;
        };
        let Some(id) = ids.get(at).cloned() else {
            continue;
        };
        let message = match outcome {
            Ok(result) => Message::Response { id, result },
            Err(error) => Message::Error {
                id: Some(id),
                error,
            },
        };
        responses[at] = Some(message.to_value());
    }
    let responses: Vec<JsValue> = responses
        .into_iter()
        .zip(&ids)
        .map(|(response, id)| {
            response.unwrap_or_else(|| {
                Message::Error {
                    id: Some(id.clone()),
                    error: RpcError::new(error_code::INTERNAL_ERROR, "Internal error"),
                }
                .to_value()
            })
        })
        .collect();
    let body = match <[JsValue; 1]>::try_from(responses) {
        Ok([single]) => single,
        Err(many) => JsValue::Array(many),
    };
    complete(200, Some(hub_js::stringify(&body)))
}
