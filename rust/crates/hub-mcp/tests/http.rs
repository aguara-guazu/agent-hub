//! The HTTP transport against the SDK 1.30.0 server.

#![allow(clippy::unwrap_used)]

use std::process::Stdio;
use std::time::Duration;

use hub_contracts::Secret;
use hub_js::{JsValue, stringify};
use hub_mcp::client::{Client, ClientError};
use hub_mcp::http::{HttpOptions, RetryBudget, connect};
use hub_mcp::network::{loopback_client, remote_client};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

const LIMIT: Duration = Duration::from_secs(20);

/// JSON, event stream, draining and redirecting endpoints, in that order.
async fn servers() -> (Child, Vec<String>) {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = Command::new("node")
        .arg(manifest.join("tests/fixtures/sdk-http-server.mjs"))
        .env("REPOSITORY", manifest.join("../../.."))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ports = lines.next_line().await.unwrap().unwrap();
    let ports: Vec<u16> = serde_json::from_str(&ports).unwrap();
    let urls = ports
        .into_iter()
        .map(|port| format!("http://127.0.0.1:{port}/mcp"))
        .collect();
    (child, urls)
}

fn options(url: &str, retry: Option<RetryBudget>) -> HttpOptions {
    let client = if retry.is_some() {
        loopback_client()
    } else {
        remote_client()
    };
    HttpOptions {
        client: client.unwrap(),
        url: url.to_owned(),
        headers: vec![("x-key".to_owned(), Secret::new("synthetic"))],
        auth: None,
        retry,
    }
}

async fn exercise(url: &str, retry: Option<RetryBudget>) -> String {
    let channels = connect(options(url, retry)).unwrap();
    let client = Client::connect(channels, "agenthub", "0.2.0", LIMIT)
        .await
        .unwrap();
    assert_eq!(client.list_tools(LIMIT).await.unwrap().len(), 1);
    let empty = JsValue::Object(Vec::new());
    let result = client
        .call_tool("headers", empty, None, LIMIT)
        .await
        .unwrap();
    client.close();
    stringify(&result)
}

#[tokio::test]
async fn talks_to_json_and_streaming_servers() {
    let (_child, urls) = servers().await;
    let expected = r#"{"content":[{"type":"text","text":"[\"synthetic\",\"2025-11-25\"]"}]}"#;
    assert_eq!(exercise(&urls[0], None).await, expected);
    assert_eq!(exercise(&urls[1], None).await, expected);
    let retry = Some(RetryBudget::default());
    assert_eq!(exercise(&urls[2], retry).await, expected);
}

#[tokio::test]
async fn a_refusal_is_a_transport_error() {
    let (_child, urls) = servers().await;
    let channels = connect(options(&urls[2], None)).unwrap();
    let refused = Client::connect(channels, "agenthub", "0.2.0", LIMIT).await;
    let Err(ClientError::Transport(error)) = refused else {
        panic!("expected a transport error");
    };
    assert_eq!(error.status, Some(503));
}

#[tokio::test]
async fn a_redirect_to_another_origin_drops_authorization() {
    let (_child, urls) = servers().await;
    let response = remote_client()
        .unwrap()
        .post(&urls[3])
        .header("authorization", "Bearer synthetic")
        .header("x-key", "synthetic")
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), r#"[null,"synthetic"]"#);
}
