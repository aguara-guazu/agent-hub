#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;

use hub_js::JsValue;
use hub_mcp::http_server::{HttpRequest, HttpResponse, handle};
use hub_mcp::peer::HandlerFuture;
use hub_mcp::server::{ServerInfo, Tools};
use serde_json::{Value, json};
use tokio::process::Command;

struct Echo;

impl Tools for Echo {
    fn list(&self) -> HandlerFuture {
        Box::pin(async {
            Ok(
                hub_js::parse(r#"{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}"#)
                    .unwrap(),
            )
        })
    }

    fn call(&self, params: JsValue) -> HandlerFuture {
        Box::pin(async move {
            let name = params.get("name").unwrap().clone();
            let content = JsValue::Object(vec![
                ("type".into(), JsValue::String("text".into())),
                ("text".into(), name),
            ]);
            Ok(JsValue::Object(vec![(
                "content".into(),
                JsValue::Array(vec![content]),
            )]))
        })
    }
}

fn cases() -> Vec<Value> {
    let both = "application/json, text/event-stream";
    let post = |body: Value| json!({ "method": "POST", "headers": { "accept": both, "content-type": "application/json" }, "body": body });
    let request = |id: Value, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let initialize = request(
        json!(0),
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "c", "version": "1" } }),
    );
    let call = request(json!("a"), "tools/call", json!({ "name": "echo" }));
    let list = request(json!(2), "tools/list", json!({}));
    let notification = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let mut cases = vec![
        post(initialize.clone()),
        post(call.clone()),
        post(list.clone()),
        post(json!([call, list])),
        post(json!([list])),
        post(json!([])),
        post(notification.clone()),
        post(json!([notification, list])),
        post(request(json!(3), "ping", json!({}))),
        post(request(json!(4), "resources/list", json!({}))),
        post(json!([initialize, list])),
        post(json!({ "jsonrpc": "1.0", "id": 1, "method": "ping" })),
        json!({ "method": "POST", "headers": { "accept": "application/json", "content-type": "application/json" }, "body": list }),
        json!({ "method": "POST", "headers": { "accept": both, "content-type": "text/plain" }, "body": list }),
        json!({ "method": "POST", "headers": { "accept": both, "content-type": "Application/JSON; charset=utf-8" }, "body": list }),
        json!({ "method": "POST", "headers": { "accept": both, "content-type": "application/json", "mcp-protocol-version": "1999-01-01" }, "body": list }),
        json!({ "method": "GET", "headers": { "accept": "text/event-stream" }, "body": null }),
        json!({ "method": "GET", "headers": { "accept": "application/json" }, "body": null }),
        json!({ "method": "DELETE", "headers": {}, "body": null }),
        json!({ "method": "PUT", "headers": {}, "body": null }),
    ];
    for task in [json!({}), json!({ "ttl": 5 })] {
        let params = json!({ "name": "echo", "task": task });
        cases.push(post(request(json!(5), "tools/call", params)));
    }
    cases.push(post(request(json!(6), "tools/list", json!({ "task": {} }))));
    cases.push(post(request(json!(7), "ping", json!({ "task": {} }))));
    // A string body travels as written: `1e400` has no JSON value of its own.
    cases.push(post(Value::String(
        r#"{"jsonrpc":"2.0","id":8,"method":"tools/list","params":{"task":{"ttl":1e400}}}"#.into(),
    )));
    cases
}

#[tokio::test]
async fn answers_as_the_stateless_transport_of_1_0_1() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cases = cases();
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/sdk-http-responses.mjs"))
        .arg(Value::Array(cases.clone()).to_string())
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .await
        .unwrap();
    let expected: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(expected.len(), cases.len());

    for (case, expected) in cases.iter().zip(expected) {
        let header = |name: &str| case["headers"][name].as_str();
        let info = ServerInfo {
            name: "fixture".into(),
            version: "1".into(),
            instructions: Some("note".into()),
            announces_changes: true,
        };
        let request = HttpRequest {
            method: case["method"].as_str().unwrap(),
            accept: header("accept"),
            content_type: header("content-type"),
            protocol_version: header("mcp-protocol-version"),
            body: (!case["body"].is_null()).then(|| match case["body"].as_str() {
                Some(written) => hub_js::parse(written).unwrap(),
                None => JsValue::from(&case["body"]),
            }),
        };
        let actual = match handle(info, Arc::new(Echo), request).await {
            HttpResponse::Complete {
                status,
                headers,
                body,
            } => {
                let kind = headers
                    .iter()
                    .find(|(name, _)| *name == "content-type")
                    .map(|(_, value)| *value);
                json!({ "status": status, "type": kind, "body": body.unwrap_or_default() })
            }
            HttpResponse::EventStream { headers } => {
                json!({ "status": 200, "type": headers[0].1, "body": "" })
            }
        };
        assert_eq!(actual, expected, "{case}");
    }
}
