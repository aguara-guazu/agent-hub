//! The client against the SDK 1.30.0 server as a child process.

use std::ffi::OsString;
use std::time::Duration;

use hub_js::{JsValue, stringify};
use hub_mcp::child::{Errors, spawn};
use hub_mcp::client::{Client, ClientError};
use hub_mcp::protocol::error_code;
use hub_mcp::transport::Channels;

const LIMIT: Duration = Duration::from_secs(20);

/// The SDK lives in the repository's `node_modules`; without it the test cannot run.
fn repository() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

#[tokio::test]
async fn talks_to_the_sdk_server() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/sdk-server.mjs")
        .to_string_lossy()
        .into_owned();
    let env = [(OsString::from("REPOSITORY"), repository().into_os_string())];
    let (channels, server) = spawn("node", &[script], env, None, Errors::Discarded).unwrap();
    let client = Client::connect(channels, "agenthub", "0.2.0", LIMIT)
        .await
        .unwrap();

    let tools = client.list_tools(LIMIT).await.unwrap();
    assert_eq!(tools.len(), 5);

    let arguments = hub_js::parse(r#"{"b":1.0,"a":"\ud800"}"#).unwrap();
    let meta = hub_js::parse(r#"{"trace":"t"}"#).unwrap();
    let result = client
        .call_tool("echo", arguments, Some(meta), LIMIT)
        .await
        .unwrap();
    // The SDK server parses the request before echoing it, which moves `_meta` first.
    assert_eq!(
        stringify(&result),
        r#"{"content":[{"type":"text","text":"{\"_meta\":{\"trace\":\"t\"},\"name\":\"echo\",\"arguments\":{\"b\":1,\"a\":\"\\ud800\"}}"}],"extra":true}"#
    );

    let empty = JsValue::Object(Vec::new());
    // Declared `outputSchema`, missing or nonconforming `structuredContent`: both are forwarded.
    for (name, expected) in [
        (
            "structured",
            r#"{"content":[{"type":"text","text":"{\"name\":\"structured\",\"arguments\":{}}"}],"extra":true}"#,
        ),
        (
            "mismatch",
            r#"{"content":[],"structuredContent":{"other":1}}"#,
        ),
    ] {
        let result = client.call_tool(name, empty.clone(), None, LIMIT).await;
        assert_eq!(stringify(&result.unwrap()), expected);
    }
    let tasked = client
        .call_tool("tasked", empty.clone(), None, LIMIT)
        .await
        .unwrap_err();
    let ClientError::Rpc(tasked) = tasked else {
        panic!("expected an MCP error");
    };
    assert_eq!(tasked.code, error_code::INVALID_REQUEST);

    let failed = client
        .call_tool("boom", empty, None, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(failed.to_string(), "MCP error -32603: boom");
    assert!(!client.is_closed());

    client.close();
    drop(client);
    server.close().await;
}

/// Whoever asks may stop waiting before the server answers.
#[tokio::test]
async fn an_abandoned_connection_is_closed() {
    let (outgoing, mut sent) = tokio::sync::mpsc::channel(4);
    let (answers, incoming) = tokio::sync::mpsc::channel(4);
    let channels = Channels { outgoing, incoming };
    let connecting = Client::connect(channels, "agenthub", "0.2.0", LIMIT);
    let waited = tokio::time::timeout(Duration::from_millis(50), connecting).await;
    assert!(waited.is_err());
    assert!(sent.recv().await.is_some());
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while sent.recv().await.is_some() {}
        answers.closed().await;
    });
    assert!(closed.await.is_ok());
}
