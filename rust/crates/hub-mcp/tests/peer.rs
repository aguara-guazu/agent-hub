//! Lifecycle of requests between two peers over in-memory stdio.

#![allow(clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use hub_js::JsValue;
use hub_mcp::peer::{Handler, HandlerFuture, Peer, RequestError};
use hub_mcp::protocol::error_code;
use hub_mcp::stdio::stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex, split};

struct Echo;

impl Handler for Echo {
    fn request(&self, method: &str, params: Option<JsValue>) -> Option<HandlerFuture> {
        match method {
            "echo" => Some(Box::pin(async move { Ok(params.unwrap_or(JsValue::Null)) })),
            "never" => Some(Box::pin(std::future::pending())),
            _ => None,
        }
    }
}

fn pair() -> (Peer, Peer) {
    let (near, far) = duplex(1 << 16);
    let start = |end, handler: Arc<dyn Handler>| {
        let (reader, writer) = split(end);
        Peer::start(stdio(reader, writer).channels, handler)
    };
    (start(near, Arc::new(())), start(far, Arc::new(Echo)))
}

fn code(error: RequestError) -> i64 {
    match error {
        RequestError::Rpc(error) => error.code,
        RequestError::Transport(error) => panic!("{error}"),
    }
}

const LONG: Duration = Duration::from_secs(5);

#[tokio::test]
async fn answers_ping_results_and_unknown_methods() {
    let (client, _server) = pair();
    let params = hub_js::parse(r#"{"a":1}"#).unwrap();
    let echoed = client.request("echo", Some(params.clone()), LONG).await;
    assert_eq!(echoed, Ok(params));
    let pong = client.request("ping", None, LONG).await;
    assert_eq!(pong, Ok(JsValue::Object(Vec::new())));
    let unknown = client.request("nope", None, LONG).await.unwrap_err();
    assert_eq!(code(unknown), error_code::METHOD_NOT_FOUND);
}

#[tokio::test]
async fn a_timeout_cancels_and_a_close_fails_what_is_pending() {
    let (near, far) = duplex(1 << 16);
    let (reader, writer) = split(near);
    let client = Peer::start(stdio(reader, writer).channels, Arc::new(()));
    let (far_read, mut far_write) = split(far);
    let mut lines = BufReader::new(far_read).lines();

    let timed_out = client
        .request("slow", None, Duration::from_millis(20))
        .await
        .unwrap_err();
    assert_eq!(code(timed_out), error_code::REQUEST_TIMEOUT);
    assert_eq!(
        lines.next_line().await.unwrap().unwrap(),
        r#"{"method":"slow","jsonrpc":"2.0","id":0}"#
    );
    assert_eq!(
        lines.next_line().await.unwrap().unwrap(),
        r#"{"method":"notifications/cancelled","params":{"requestId":0,"reason":"McpError: MCP error -32001: Request timed out"},"jsonrpc":"2.0"}"#
    );

    let waiting = {
        let client = client.clone();
        tokio::spawn(async move { client.request("slow", None, LONG).await })
    };
    lines.next_line().await.unwrap().unwrap();
    far_write.shutdown().await.unwrap();
    let closed = waiting.await.unwrap().unwrap_err();
    assert_eq!(code(closed), error_code::CONNECTION_CLOSED);
    assert!(client.is_closed());
}

#[tokio::test]
async fn a_cancelled_request_gets_no_response() {
    let (near, far) = duplex(1 << 16);
    let (reader, writer) = split(far);
    let _server = Peer::start(stdio(reader, writer).channels, Arc::new(Echo));
    let (near_read, mut near_write) = split(near);
    near_write
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"never\"}\n\
              {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n\
              {\"jsonrpc\":\"2.0\",\"id\":\"x\",\"method\":\"ping\"}\n",
        )
        .await
        .unwrap();
    let mut lines = BufReader::new(near_read).lines();
    assert_eq!(
        lines.next_line().await.unwrap().unwrap(),
        r#"{"result":{},"jsonrpc":"2.0","id":"x"}"#
    );
}
