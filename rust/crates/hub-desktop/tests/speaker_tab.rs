//! The page of the tab, with this crate and with 1.0.3 asked the same. Needs `node`, `desktop/dist`
//! and `node_modules`.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::repository;
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::modules::transcriptions::speakers::tab::{OnPicture, Sent, Tab};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/modules/transcriptions/speakers/speaker-tab.js")
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

/// Who serves the page.
enum Side {
    Ours {
        tab: Tab,
        texts: Arc<Texts>,
        calls: Arc<Mutex<Vec<Value>>>,
    },
    Theirs {
        node: Child,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
    },
}

fn line(output: &mut BufReader<ChildStdout>) -> Value {
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

impl Side {
    async fn ours() -> (Self, String) {
        let texts = Arc::new(Texts::new(Language::Es));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let told = calls.clone();
        let on_picture: OnPicture = Arc::new(move |sent: Sent| {
            let told = told.clone();
            Box::pin(async move {
                if sent.picture[16..20] == 99_u32.to_be_bytes() {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                }
                let call = json!([sent.tile, sent.picture.len(), (sent.connected)()]);
                told.lock().unwrap().push(call);
                sent.tile
            })
        });
        let tab = Tab::open(texts.clone(), Arc::new(now), on_picture);
        let tab = tab.await.unwrap();
        let url = tab.url.clone();
        (Self::Ours { tab, texts, calls }, url)
    }

    fn theirs() -> (Self, String) {
        let mut node = Command::new("node");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        node.arg(fixtures.join("speaker-tab-reference.mjs"))
            .env("REPOSITORY", repository())
            .env("SCRIPT", script())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut node = node.spawn().unwrap();
        let input = node.stdin.take().unwrap();
        let mut output = BufReader::new(node.stdout.take().unwrap());
        let url = line(&mut output).as_str().unwrap().to_owned();
        let side = Self::Theirs {
            node,
            input,
            output,
        };
        (side, url)
    }

    fn tell(&mut self, command: &str, value: &Value) -> Value {
        match self {
            Self::Ours { tab, texts, calls } => match command {
                "sample" => {
                    tab.sample(value.as_f64().unwrap());
                    Value::Null
                }
                "language" => {
                    texts.speak(Language::En);
                    Value::Null
                }
                "close" => {
                    tab.close();
                    Value::Null
                }
                _ => std::mem::take(&mut *calls.lock().unwrap()).into(),
            },
            Self::Theirs { input, output, .. } => {
                writeln!(input, "{}", json!([command, value])).unwrap();
                line(output)
            }
        }
    }
}

impl Drop for Side {
    fn drop(&mut self) {
        if let Self::Theirs { node, .. } = self {
            let _ = node.kill();
            let _ = node.wait();
        }
    }
}

struct Address {
    /// `127.0.0.1:port`.
    host: String,
    prefix: String,
}

impl Address {
    fn of(url: &str) -> Self {
        let rest = url.strip_prefix("http://").unwrap();
        let (host, prefix) = rest.split_at(rest.find('/').unwrap());
        Self {
            host: host.to_owned(),
            prefix: prefix.to_owned(),
        }
    }

    async fn open(&self, head: &str, body: &[u8]) -> TcpStream {
        let head = head
            .replace("{prefix}", &self.prefix)
            .replace("{host}", &self.host);
        let mut stream = TcpStream::connect(&self.host).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        stream
    }

    /// The status, the headers that both write and the body of an answer that ends.
    async fn ask(&self, head: &str, body: &[u8]) -> Value {
        let mut stream = self
            .open(&format!("{head}Connection: close\r\n\r\n"), body)
            .await;
        let mut answer = Vec::new();
        let ended = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut answer));
        let _ = ended.await.unwrap();
        let answer = String::from_utf8_lossy(&answer).into_owned();
        read(&answer)
    }
}

/// The status, the headers that matter and the body.
fn read(answer: &str) -> Value {
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let kept = [
        "cache-control",
        "referrer-policy",
        "x-content-type-options",
        "content-security-policy",
        "permissions-policy",
        "content-type",
    ];
    let mut headers: Vec<String> = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .filter(|(name, _)| kept.contains(&name.as_str()))
        .map(|(name, value)| format!("{name}: {value}"))
        .collect();
    headers.sort();
    // Node writes in chunks what has no length of its own.
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    let body = if chunked {
        joined(body)
    } else {
        body.to_owned()
    };
    json!({ "status": status, "headers": headers, "body": body })
}

fn joined(body: &str) -> String {
    let mut rest = body.as_bytes();
    let mut whole = Vec::new();
    while let Some(at) = rest.windows(2).position(|pair| pair == b"\r\n") {
        let size = std::str::from_utf8(&rest[..at]).unwrap();
        let size = usize::from_str_radix(size, 16).unwrap();
        if size == 0 {
            break;
        }
        whole.extend_from_slice(&rest[at + 2..at + 2 + size]);
        rest = &rest[at + 4 + size..];
    }
    String::from_utf8(whole).unwrap()
}

/// Reads of a stream until `ends` is in it.
async fn until(stream: &mut TcpStream, held: &mut String, ends: &str) {
    while !held.contains(ends) {
        let mut piece = [0; 1024];
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut piece));
        let read = read.await.unwrap().unwrap();
        assert!(read > 0, "the stream ended: {held}");
        held.push_str(&String::from_utf8_lossy(&piece[..read]));
    }
}

fn png(length: usize, width: u32, height: u32) -> Vec<u8> {
    let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    data.extend(width.to_be_bytes());
    data.extend(height.to_be_bytes());
    data.resize(length, 0);
    data
}

/// Everything that is asked of a side, and what it answered.
async fn asked(side: &mut Side, url: &str) -> Vec<(String, Value)> {
    let address = Address::of(url);
    let mut told: Vec<(String, Value)> = Vec::new();
    let get = |route: &str| format!("GET {{prefix}}{route} HTTP/1.1\r\nHost: {{host}}\r\n");
    let plain = [
        ("page", get("")),
        ("page with query", get("?x=1")),
        ("script", get("speaker-tab.js")),
        ("unknown", get("other")),
        (
            "prefix",
            "GET /other/ HTTP/1.1\r\nHost: {host}\r\n".to_owned(),
        ),
        (
            "host",
            "GET {prefix} HTTP/1.1\r\nHost: localhost\r\n".to_owned(),
        ),
        ("foreign", get("") + "Origin: http://evil.test\r\n"),
        ("own origin", get("") + "Origin: http://{host}\r\n"),
        (
            "post page",
            "POST {prefix} HTTP/1.1\r\nHost: {host}\r\n".to_owned(),
        ),
        (
            "put frame",
            "PUT {prefix}frame HTTP/1.1\r\nHost: {host}\r\n".to_owned(),
        ),
    ];
    for (name, head) in plain {
        told.push((name.to_owned(), address.ask(&head, b"").await));
    }
    side.tell("language", &json!("en"));
    told.push((
        "page in english".to_owned(),
        address.ask(&get(""), b"").await,
    ));

    let post = |query: &str, lease: &str, kind: &str, length: &str| {
        format!(
            "POST {{prefix}}frame?{query} HTTP/1.1\r\nHost: {{host}}\r\nOrigin: http://{{host}}\r\nX-Hub-Session: {lease}\r\nContent-Type: {kind}\r\n{length}"
        )
    };
    let sized = |length: usize| format!("Content-Length: {length}\r\n");
    let fine = || format!("at={}&tile=1", now());
    let good = png(64, 7, 3);
    let without = address
        .ask(&post(&fine(), "x", "image/png", &sized(64)), &good)
        .await;
    told.push(("frame without a page".to_owned(), without));

    let events = "GET {prefix}events HTTP/1.1\r\nHost: {host}\r\n\r\n";
    let mut stream = address.open(events, b"").await;
    let mut held = String::new();
    until(&mut stream, &mut held, "\n\n").await;
    let lease = held
        .split("data: ")
        .nth(1)
        .unwrap()
        .split('\n')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(lease.len(), 48, "{held}");
    let mut head = read(&held);
    head["body"] = Value::Null;
    told.push(("events".to_owned(), head));
    told.push((
        "second page".to_owned(),
        address.ask(&get("events"), b"").await,
    ));

    let old = format!("at={}&tile=1", now() - 16_000);
    let early = format!("at={}&tile=1", now() + 16_000);
    let tile_two = format!("at={}&tile=2", now());
    let tile_zero = format!("at={}&tile=0", now());
    let no_tile = format!("at={}", now());
    let cases: Vec<(&str, String, Vec<u8>)> = vec![
        (
            "lease",
            post(&fine(), "x", "image/png", &sized(64)),
            good.clone(),
        ),
        (
            "no origin",
            post(&fine(), &lease, "image/png", &sized(64)).replace("Origin: http://{host}\r\n", ""),
            good.clone(),
        ),
        (
            "kind",
            post(&fine(), &lease, "image/jpeg", &sized(64)),
            good.clone(),
        ),
        (
            "empty",
            post(&fine(), &lease, "image/png", &sized(0)),
            Vec::new(),
        ),
        (
            "heavy",
            post(&fine(), &lease, "image/png", &sized(3_000_001)),
            Vec::new(),
        ),
        (
            "no length",
            post(&fine(), &lease, "image/png", ""),
            Vec::new(),
        ),
        (
            "no time",
            post("tile=1", &lease, "image/png", &sized(64)),
            good.clone(),
        ),
        (
            "words",
            post("at=now&tile=1", &lease, "image/png", &sized(64)),
            good.clone(),
        ),
        (
            "old",
            post(&old, &lease, "image/png", &sized(64)),
            good.clone(),
        ),
        (
            "early",
            post(&early, &lease, "image/png", &sized(64)),
            good.clone(),
        ),
        (
            "tile two",
            post(&tile_two, &lease, "image/png", &sized(64)),
            good.clone(),
        ),
        (
            "no tile",
            post(&no_tile, &lease, "image/png", &sized(64)),
            good.clone(),
        ),
        (
            "short",
            post(&fine(), &lease, "image/png", &sized(23)),
            png(23, 7, 3),
        ),
        (
            "not a png",
            post(&fine(), &lease, "image/png", &sized(64)),
            vec![1; 64],
        ),
        (
            "many points",
            post(&fine(), &lease, "image/png", &sized(64)),
            png(64, 3000, 2001),
        ),
        (
            "most points",
            post(&fine(), &lease, "image/png", &sized(64)),
            png(64, 3000, 2000),
        ),
        (
            "read",
            post(&fine(), &lease, "image/png", &sized(24)),
            png(24, 7, 3),
        ),
        (
            "not read",
            post(&tile_zero, &lease, "image/png", &sized(64)),
            good.clone(),
        ),
    ];
    for (name, head, body) in cases {
        told.push((name.to_owned(), address.ask(&head, &body).await));
    }
    told.push(("calls".to_owned(), side.tell("calls", &Value::Null)));

    let slow = post(&fine(), &lease, "image/png", &sized(64));
    let mut first = address
        .open(&format!("{slow}Connection: close\r\n\r\n"), &png(64, 99, 3))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let busy = address
        .ask(&post(&fine(), &lease, "image/png", &sized(64)), &good)
        .await;
    told.push(("busy".to_owned(), busy));
    let mut answer = String::new();
    first.read_to_string(&mut answer).await.unwrap();
    told.push(("slow".to_owned(), read(&answer)));
    side.tell("calls", &Value::Null);

    // Which levels reach the page, without their times.
    for (level, wait) in [
        (0.001, 0),
        (0.5, 0),
        (0.5, 0),
        (0.001, 0),
        (0.0, 0),
        (0.5, 0),
        (0.5, 500),
        (0.5, 0),
        (0.0, 0),
        (0.0, 500),
    ] {
        tokio::time::sleep(Duration::from_millis(wait)).await;
        side.tell("sample", &json!(level));
    }
    side.tell("sample", &json!(0.2));
    let mut held = String::new();
    while held.matches("data: ").count() < 5 {
        let ends = "data: ";
        let mut piece = [0; 1024];
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut piece));
        let read = read
            .await
            .unwrap_or_else(|_| panic!("{ends} {held}"))
            .unwrap();
        held.push_str(&String::from_utf8_lossy(&piece[..read]));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut piece = [0; 1024];
    if let Ok(Ok(read)) =
        tokio::time::timeout(Duration::from_millis(100), stream.read(&mut piece)).await
    {
        held.push_str(&String::from_utf8_lossy(&piece[..read]));
    }
    let levels: Vec<&str> = held
        .split("data: ")
        .skip(1)
        .map(|data| &data[..1])
        .collect();
    told.push(("levels".to_owned(), json!(levels)));

    // The page leaves while a picture arrives.
    let slow = post(&fine(), &lease, "image/png", &sized(64));
    let mut half = address
        .open(&format!("{slow}Connection: close\r\n\r\n"), &good[..30])
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(stream);
    tokio::time::sleep(Duration::from_millis(200)).await;
    half.write_all(&good[30..]).await.unwrap();
    let mut answer = String::new();
    half.read_to_string(&mut answer).await.unwrap();
    told.push(("the page left".to_owned(), read(&answer)));
    let mut again = address.open(events, b"").await;
    let mut held = String::new();
    until(&mut again, &mut held, "\n\n").await;
    told.push(("a page after the first left".to_owned(), json!(&held[..15])));

    side.tell("close", &Value::Null);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(Duration::from_secs(5), again.read_to_end(&mut rest)).await;
    told.push(("the stream ends".to_owned(), json!(ended.is_ok())));
    let gone = TcpStream::connect(&address.host).await.is_err();
    told.push(("nobody listens".to_owned(), json!(gone)));
    told
}

#[tokio::test]
async fn the_page_of_the_tab_answers_as_1_0_3() {
    let (mut ours, url) = Side::ours().await;
    let ours = asked(&mut ours, &url).await;
    let (mut theirs, url) = Side::theirs();
    let theirs = asked(&mut theirs, &url).await;
    assert_eq!(ours.len(), theirs.len());
    for ((name, ours), (_, theirs)) in ours.iter().zip(&theirs) {
        assert_eq!(ours, theirs, "{name}");
    }
}

/// The script of the page is the one that 1.0.3 builds from its sources, without the comments that
/// name them.
#[test]
fn the_script_is_the_one_of_1_0_3() {
    let repository = repository();
    let program = if cfg!(windows) {
        "node_modules/.bin/esbuild.cmd"
    } else {
        "node_modules/.bin/esbuild"
    };
    let built = Command::new(repository.join(program))
        .current_dir(&repository)
        .args([
            "desktop/src/modules/transcriptions/speaker-tab-page.ts",
            "--bundle",
            "--platform=browser",
            "--format=iife",
            "--target=es2022",
            "--log-level=warning",
        ])
        .output()
        .unwrap();
    assert!(built.status.success());
    let ours = std::fs::read_to_string(script()).unwrap();
    let theirs = String::from_utf8(built.stdout).unwrap();
    let source = |line: &&str| line.trim_start().starts_with("// desktop/src/");
    let theirs: Vec<&str> = theirs.lines().filter(|line| !source(line)).collect();
    assert_eq!(ours.lines().collect::<Vec<_>>(), theirs);
}
