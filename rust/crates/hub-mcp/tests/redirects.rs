#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use hub_contracts::Secret;
use hub_mcp::http::{HttpOptions, connect};
use hub_mcp::network::remote_client;
use hub_mcp::peer::{Peer, RequestError};

struct Seen {
    path: String,
    headers: String,
}

/// Answers each request with what `route` gives for its path.
fn serve(
    listener: TcpListener,
    route: impl Fn(&str) -> (u16, String) + Send + 'static,
) -> mpsc::Receiver<Seen> {
    let (seen, received) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let mut headers = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                let line = line.to_ascii_lowercase();
                if let Some(value) = line.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let path = first.split(' ').nth(1).unwrap_or_default().to_owned();
            let (status, location) = route(&path);
            let _ = seen.send(Seen { path, headers });
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    });
    received
}

fn listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

struct NoRequests;

impl hub_mcp::peer::Handler for NoRequests {}

async fn refusal(url: String) -> String {
    let secret = |value: &str| Secret::new(value);
    let channels = connect(HttpOptions {
        client: remote_client().unwrap(),
        url,
        headers: vec![
            ("x-key".to_owned(), secret("synthetic-key")),
            ("authorization".to_owned(), secret("Bearer synthetic-token")),
            ("cookie".to_owned(), secret("synthetic-cookie")),
        ],
        auth: None,
        retry: None,
    })
    .unwrap();
    let peer = Peer::start(channels, std::sync::Arc::new(NoRequests));
    match peer.request("ping", None, Duration::from_secs(10)).await {
        Err(RequestError::Transport(error)) => error.message,
        other => format!("{other:?}"),
    }
}

fn carries(seen: &Seen) -> bool {
    ["synthetic-key", "synthetic-token", "synthetic-cookie"]
        .iter()
        .all(|value| seen.headers.contains(value))
}

fn carries_none(seen: &Seen) -> bool {
    !seen.headers.contains("synthetic")
}

#[tokio::test]
async fn the_same_origin_keeps_the_headers() {
    let (server, port) = listener();
    let seen = serve(server, |path| match path {
        "/a" => (307, "/b".to_owned()),
        _ => (401, String::new()),
    });
    let message = refusal(format!("http://127.0.0.1:{port}/a")).await;
    assert!(carries(&seen.recv().unwrap()));
    let second = seen.recv().unwrap();
    assert_eq!(second.path, "/b");
    assert!(carries(&second));
    assert!(!message.contains("otro host"), "{message}");
}

#[tokio::test]
async fn another_port_or_host_loses_them_for_the_rest_of_the_chain() {
    for host in ["127.0.0.1", "localhost"] {
        let (origin, port) = listener();
        let (other, other_port) = listener();
        let first = serve(origin, move |path| match path {
            "/a" => (307, format!("http://{host}:{other_port}/away")),
            _ => (403, String::new()),
        });
        let second = serve(other, move |_| {
            (308, format!("http://127.0.0.1:{port}/back?key=hidden"))
        });
        let message = refusal(format!("http://127.0.0.1:{port}/a")).await;
        assert!(carries(&first.recv().unwrap()));
        assert!(carries_none(&second.recv().unwrap()));
        let back = first.recv().unwrap();
        assert_eq!(back.path, "/back?key=hidden");
        assert!(carries_none(&back));
        assert!(
            message.contains(&format!("otro host, http://127.0.0.1:{port}/back,")),
            "{message}"
        );
        assert!(!message.contains("hidden") && !message.contains("synthetic"));
    }
}

#[tokio::test]
async fn the_twenty_first_redirect_fails() {
    let (server, port) = listener();
    let seen = serve(server, |_| (307, "/again".to_owned()));
    let message = refusal(format!("http://127.0.0.1:{port}/a")).await;
    assert!(message.contains("demasiadas redirecciones"), "{message}");
    assert_eq!(seen.try_iter().count(), 21);
}
