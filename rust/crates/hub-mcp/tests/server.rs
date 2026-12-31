//! The SDK 1.30.0 client against this server.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use hub_js::{JsValue, stringify};
use hub_mcp::peer::HandlerFuture;
use hub_mcp::server::{Server, ServerInfo, Tools};
use hub_mcp::stdio::stdio;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

struct Fixture;

impl Tools for Fixture {
    fn list(&self) -> HandlerFuture {
        Box::pin(async {
            Ok(
                hub_js::parse(r#"{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}"#)
                    .unwrap_or(JsValue::Null),
            )
        })
    }

    fn call(&self, params: JsValue) -> HandlerFuture {
        Box::pin(async move {
            let content = format!(
                r#"{{"content":[{{"type":"text","text":{},"dropped":1}}]}}"#,
                stringify(&JsValue::String(
                    stringify(params.get("arguments").unwrap_or(&JsValue::Null))
                        .as_str()
                        .into()
                ))
            );
            Ok(hub_js::parse(&content).unwrap_or(JsValue::Null))
        })
    }
}

#[tokio::test]
async fn serves_the_sdk_client() {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = Command::new("node")
        .arg(manifest.join("tests/fixtures/sdk-client.mjs"))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let channels = stdio(child.stdout.take().unwrap(), child.stdin.take().unwrap()).channels;
    let info = ServerInfo {
        name: "agenthub".to_owned(),
        version: "9".to_owned(),
        instructions: Some("do".to_owned()),
        announces_changes: true,
    };
    let server = Server::start(channels, info, Arc::new(Fixture));

    let limit = Duration::from_secs(20);
    let observed = tokio::time::timeout(limit, async {
        while !server.client_has_roots() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let roots = server.list_roots(limit).await.unwrap();
        assert_eq!(roots, ["file:///synthetic"]);
        server.tool_list_changed().await.unwrap();
        let mut report = String::new();
        let mut errors = child.stderr.take().unwrap();
        errors.read_to_string(&mut report).await.unwrap();
        report
    })
    .await
    .unwrap();

    assert_eq!(
        observed.trim_end(),
        r#"{"version":{"name":"agenthub","version":"9"},"capabilities":{"tools":{"listChanged":true}},"instructions":"do","tools":[{"name":"echo","inputSchema":{"type":"object"}}],"called":{"content":[{"type":"text","text":"{\"b\":1,\"a\":\"x\"}"}]},"unknown":"MCP error -32601: Method not found","notified":true}"#
    );
}
