//! The deepest message 1.0.1 data can carry, through the stdio and HTTP transports, on threads of
//! `JSON_THREAD_STACK`.

#![allow(clippy::unwrap_used)]

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use hub_js::{JSON_THREAD_STACK, JsValue, stringify};
use hub_mcp::child::{Errors, spawn};
use hub_mcp::client::Client;
use hub_mcp::http::{HttpOptions, connect};
use hub_mcp::network::remote_client;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const LIMIT: Duration = Duration::from_secs(20);
/// Short, for the answer that is never read.
const REFUSED: Duration = Duration::from_secs(2);

fn fixture() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/deep-server.mjs")
        .to_string_lossy()
        .into_owned()
}

/// Runs `work` on a thread and a runtime as the product builds them.
fn on_json_stack<F: Future<Output = ()>>(work: impl FnOnce() -> F + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(JSON_THREAD_STACK)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .thread_stack_size(JSON_THREAD_STACK)
                .build()
                .unwrap()
                .block_on(work());
        })
        .unwrap()
        .join()
        .unwrap();
}

/// 999 levels arrive whole; past the limit only that request fails.
async fn exercise(client: Client) {
    let call = |depth: &str, limit| {
        let client = &client;
        let depth = depth.to_owned();
        async move {
            let empty = JsValue::Object(Vec::new());
            client.call_tool(&depth, empty, None, limit).await
        }
    };
    let deep = call("999", LIMIT).await.unwrap();
    assert_eq!(stringify(&deep.clone()).matches('[').count(), 997);
    drop(deep);
    assert!(call("1001", REFUSED).await.is_err());
    assert!(call("100000", REFUSED).await.is_err());
    assert!(call("4", LIMIT).await.is_ok());
    client.close();
}

#[test]
fn deep_results_over_stdio() {
    on_json_stack(|| async {
        let args = [fixture(), "stdio".to_owned()];
        let env: [(OsString, OsString); 0] = [];
        let (channels, _server) = spawn("node", &args, env, None, Errors::Discarded).unwrap();
        exercise(
            Client::connect(channels, "agenthub", "0.2.0", LIMIT)
                .await
                .unwrap(),
        )
        .await;
    });
}

#[test]
fn deep_results_over_http() {
    on_json_stack(|| async {
        let mut server = Command::new("node")
            .args([fixture(), "http".to_owned()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let port = lines.next_line().await.unwrap().unwrap();
        let channels = connect(HttpOptions {
            client: remote_client().unwrap(),
            url: format!("http://127.0.0.1:{port}/mcp"),
            headers: Vec::new(),
            auth: None,
            retry: None,
        })
        .unwrap();
        exercise(
            Client::connect(channels, "agenthub", "0.2.0", LIMIT)
                .await
                .unwrap(),
        )
        .await;
    });
}
