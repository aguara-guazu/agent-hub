//! The request shapes shared by the broker client and the hooks.

use std::time::Duration;

use hmac::{Hmac, Mac};
use hub_gateway::native_process::{Inspection, inspect_native_process};
use hub_js::JsValue;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use sha2::Sha256;
use url::Url;

use crate::js::{coerce, text};

pub(crate) const NATIVE_PATH: &str = "/api/memory/chat/native";

/// Routing capability of one native conversation, derived from the daemon token.
pub(crate) fn session_key(token: &str, agent_id: &str, native_id: &str) -> String {
    let message = hub_js::stringify(&JsValue::Array(vec![text(agent_id), text(native_id)]));
    // HMAC accepts keys of any length.
    Hmac::<Sha256>::new_from_slice(token.as_bytes())
        .map(|mut mac| {
            mac.update(message.as_bytes());
            hex::encode(mac.finalize().into_bytes())
        })
        .unwrap_or_default()
}

/// The broker is only ever addressed on this machine.
pub(crate) fn is_local(url: &Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

/// Status and JSON body of a POST; `None` without an answer within `limit`.
pub(crate) async fn post(
    client: &Client,
    url: &Url,
    token: &str,
    body: &JsValue,
    limit: Duration,
) -> Option<(u16, Option<JsValue>)> {
    let request = client
        .post(url.clone())
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(CONTENT_TYPE, "application/json")
        .body(hub_js::stringify(body));
    let exchange = async {
        let response = request.send().await.ok()?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .await
            .ok()
            .and_then(|bytes| hub_js::parse(&String::from_utf8_lossy(&bytes)).ok());
        Some((status, body))
    };
    tokio::time::timeout(limit, exchange).await.ok().flatten()
}

/// Truthiness of an optional member.
pub(crate) fn truthy(value: Option<&JsValue>) -> bool {
    match value {
        None | Some(JsValue::Null) => false,
        Some(JsValue::Bool(found)) => *found,
        Some(JsValue::Number(found)) => *found != 0.0 && !found.is_nan(),
        Some(JsValue::String(found)) => !found.to_string_lossy().is_empty(),
        Some(_) => true,
    }
}

/// A member interpolated into a template literal.
pub(crate) fn shown(record: Option<&JsValue>, key: &str) -> String {
    record
        .and_then(|record| record.get(key))
        .map_or_else(|| "undefined".into(), coerce)
}

/// `left ?? right`.
pub(crate) fn coalesce<'a>(
    left: Option<&'a JsValue>,
    right: Option<&'a JsValue>,
) -> Option<&'a JsValue> {
    left.filter(|value| !matches!(value, JsValue::Null))
        .or(right)
}

/// Whether the synchronized snapshot of an agent grants a tool.
pub(crate) fn grants(snapshot: Option<&JsValue>, tool: &str) -> bool {
    let Some(JsValue::Array(servers)) = snapshot.and_then(|found| found.get("servers")) else {
        return false;
    };
    servers.iter().any(|server| {
        matches!(server.get("tools"), Some(JsValue::Array(tools)) if tools.iter().any(|entry| {
            entry.get("name").is_some_and(|name| matches!(name, JsValue::String(_)) && coerce(name) == tool)
        }))
    })
}

/// Whether the standing order is on; only an explicit `false` turns it off.
pub(crate) fn priority_enabled(snapshot: Option<&JsValue>) -> bool {
    !matches!(
        snapshot.and_then(|found| found.get("agent_hub_priority")),
        Some(JsValue::Bool(false))
    )
}

/// Birth identity of a running process, as the two fields the broker stores.
pub(crate) async fn process_fields(pid: u32) -> Option<(u32, String)> {
    match inspect_native_process(pid).await {
        Inspection::Running(found) => Some((pid, found.started)),
        _ => None,
    }
}
