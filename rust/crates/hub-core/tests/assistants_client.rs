//! The client of the assistants for a terminal against the one of 1.0.3. Needs `node` and the
//! compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::{Value, json};

const PROJECT: &str = "0a1b2c3d-0000-4000-8000-00000000000a";
const CASE: &str = "0A1B2C3D-0000-4000-8000-00000000000B";
const PATIENCE: Duration = Duration::from_secs(60);

type Replies = Vec<(u16, &'static str)>;

/// Names the identifiers that each client makes for itself.
fn masked(body: &str) -> Value {
    let Ok(mut body) = serde_json::from_str::<Value>(body) else {
        return json!(body);
    };
    for name in ["request_id", "consumer"] {
        if let Some(made) = body.get_mut(name) {
            let lengths: Vec<usize> = made.as_str().unwrap().split('-').map(str::len).collect();
            assert_eq!(lengths, [8, 4, 4, 4, 12], "{name}");
            *made = json!("made");
        }
    }
    body
}

/// Answers one request per scripted reply and tells what it received.
fn hub(replies: Replies) -> (u16, Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        for (status, body) in replies {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let (mut asked, mut head, mut length) = (String::new(), Vec::new(), 0);
            reader.read_line(&mut asked).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let (name, value) = line.trim_end().split_once(':').unwrap_or_default();
                match name.to_lowercase().as_str() {
                    "" => break,
                    "content-length" => length = value.trim().parse().unwrap(),
                    name @ ("authorization" | "content-type") => {
                        head.push(format!("{name}:{value}"));
                    }
                    _ => {}
                }
            }
            head.sort();
            let mut sent = vec![0; length];
            reader.read_exact(&mut sent).unwrap();
            let sent = masked(&String::from_utf8(sent).unwrap());
            let _ = tell.send(json!({ "asked": asked.trim_end(), "head": head, "body": sent }));
            let size = body.len();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\nlocation: /elsewhere\r\ncontent-length: {size}\r\nconnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    (port, told)
}

#[derive(Clone, Copy)]
enum Side {
    Theirs,
    Ours,
}

impl Side {
    fn start(self, arguments: &[String], environment: &[(&str, String)]) -> Child {
        let mut command = match self {
            Self::Theirs => {
                let mut node = Command::new("node");
                node.arg(
                    Path::new(env!("AGENTHUB_REFERENCE"))
                        .join("packages/core/dist/modules/assistants/cli.js"),
                );
                node
            }
            Self::Ours => {
                let mut own = Command::new(env!("CARGO_BIN_EXE_agenthub-core"));
                own.arg("assistants");
                own
            }
        };
        for name in [
            "AGENTHUB_URL",
            "AGENTHUB_ACCESS_TOKEN",
            "AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN",
        ] {
            command.env_remove(name);
        }
        command
            .args(arguments)
            .envs(environment.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
}

struct Case {
    arguments: Vec<String>,
    /// Name of the variable and its value; `{hub}` is the address of the hub.
    environment: Vec<(&'static str, &'static str)>,
    replies: Replies,
}

fn case<const N: usize>(arguments: [&str; N], replies: Replies) -> Case {
    Case {
        arguments: arguments.map(str::to_owned).to_vec(),
        environment: vec![("AGENTHUB_URL", "{hub}"), ("AGENTHUB_ACCESS_TOKEN", "tok")],
        replies,
    }
}

fn with(mut case: Case, environment: &[(&'static str, &'static str)]) -> Case {
    case.environment = environment.to_vec();
    case
}

fn place(case: &Case, port: u16) -> Vec<(&'static str, String)> {
    let hub = format!("http://127.0.0.1:{port}");
    let given = case.environment.iter();
    given
        .map(|(name, value)| (*name, value.replace("{hub}", &hub)))
        .collect()
}

fn outcome(side: Side, case: &Case) -> Value {
    let (port, told) = hub(case.replies.clone());
    let child = side.start(&case.arguments, &place(case, port));
    let output = child.wait_with_output().unwrap();
    let text = |bytes: Vec<u8>| {
        String::from_utf8(bytes)
            .unwrap()
            .replace("npm run assistants -- ", "agenthub-core assistants ")
    };
    json!({
        "status": output.status.code(),
        "out": text(output.stdout),
        "error": text(output.stderr),
        "asked": told.try_iter().collect::<Vec<_>>(),
    })
}

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("hub-assistants-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

fn cases(folder: &Path) -> Vec<Case> {
    let written = |name: &str, text: &str| {
        let path = folder.join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let settings = written("settings.json", r#"{ "version": 2, "ñ": [1.50, null] }"#);
    let config = written(
        "config.json",
        r#"{ "config": { "b": 1, "a": 2 }, "version": 7, "other": true }"#,
    );
    let partial = written("partial.json", r#"{ "config": null }"#);
    let broken = written("broken.json", "{");
    let ok = || vec![(200, r#"{ "items": [1.50, "ñ"], "b": null }"#)];
    let bootstrap = [
        ("AGENTHUB_URL", "{hub}"),
        ("AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN", "boot"),
    ];
    let both = [bootstrap[0], bootstrap[1], ("AGENTHUB_ACCESS_TOKEN", "old")];
    let session = (200, r#"{"access_token":"new"}"#);
    vec![
        case([], vec![]),
        case([""], vec![]),
        case(["--help", "x"], vec![]),
        case(["other"], vec![]),
        case(["projects"], ok()),
        case(["settings"], ok()),
        case(["settings", &settings], ok()),
        case(["settings", &broken], vec![]),
        case(["overview"], ok()),
        case(["overview", ""], ok()),
        case(["overview", "¿Qué \"hay\"?"], ok()),
        case(["inbox"], ok()),
        case(["inbox", PROJECT], ok()),
        case(["inbox", "x"], vec![]),
        case(["scan"], ok()),
        case(["scan", PROJECT], ok()),
        case(["scan", "../settings"], vec![]),
        case(["config"], vec![]),
        case(["config", PROJECT], ok()),
        case(["config", PROJECT, &config], ok()),
        case(["config", PROJECT, &partial], ok()),
        case(["chat", PROJECT], ok()),
        case(["chat", PROJECT, "hola"], ok()),
        case(["chat", PROJECT, "hola", CASE], ok()),
        case(["chat", PROJECT, "hola", "x"], vec![]),
        case(["approve", CASE, "3"], ok()),
        case(["approve", CASE, " 4.0 "], ok()),
        case(["approve", CASE, "x"], ok()),
        case(["approve", CASE, ""], ok()),
        case(["approve", CASE], ok()),
        case(["delegate", PROJECT, "pm", "Preparar"], ok()),
        case(["delegate", PROJECT, "pm"], ok()),
        // What the hub refuses.
        case(["projects"], vec![(409, r#"{"detail":"Pausado"}"#)]),
        case(
            ["projects"],
            vec![(409, r#"{"detail":"","message":"Otro"}"#)],
        ),
        case(["projects"], vec![(500, r#"{"detail":null}"#)]),
        case(["projects"], vec![(307, "{}")]),
        case(["projects"], vec![(401, r#"{"detail":"Sin sesión"}"#)]),
        // The session of the owner.
        with(case(["projects"], vec![session, ok()[0]]), &bootstrap),
        with(
            case(["projects"], vec![(401, "{}"), session, ok()[0]]),
            &both,
        ),
        with(
            case(["projects"], vec![(401, "{}"), session, (401, "{}")]),
            &both,
        ),
        with(case(["projects"], vec![(403, "{}")]), &bootstrap),
        with(case(["projects"], vec![(302, "{}")]), &bootstrap),
        with(case(["projects"], vec![]), &bootstrap[..1]),
        with(
            case(["projects"], vec![]),
            &[
                ("AGENTHUB_URL", "http://example.invalid"),
                ("AGENTHUB_ACCESS_TOKEN", "tok"),
            ],
        ),
        with(
            case(["projects"], vec![]),
            &[
                ("AGENTHUB_URL", "ftp://localhost"),
                ("AGENTHUB_ACCESS_TOKEN", "tok"),
            ],
        ),
    ]
}

#[test]
fn a_terminal_asks_and_tells_as_1_0_3() {
    let folder = folder("asks");
    let cases = cases(&folder);
    std::thread::scope(|scope| {
        for some in cases.chunks(cases.len().div_ceil(4)) {
            scope.spawn(move || {
                for case in some {
                    let theirs = outcome(Side::Theirs, case);
                    let ours = outcome(Side::Ours, case);
                    let served = theirs["asked"].as_array().unwrap().len();
                    assert_eq!(served, case.replies.len(), "{:?}", case.arguments);
                    // The reason of a text that is not JSON is told in the words of each parser.
                    if case
                        .arguments
                        .last()
                        .unwrap_or(&String::new())
                        .ends_with("broken.json")
                    {
                        assert_eq!((&ours["status"], &ours["out"]), (&json!(1), &json!("")));
                        assert_eq!(theirs["status"], 1);
                        assert_ne!(ours["error"], "");
                        continue;
                    }
                    assert_eq!(ours, theirs, "{:?} {:?}", case.arguments, case.environment);
                }
            });
        }
    });
    std::fs::remove_dir_all(folder).unwrap();
}

fn lines(stream: impl Read + Send + 'static) -> Receiver<String> {
    let (tell, told) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let _ = tell.send(line);
        }
    });
    told
}

/// What a client that watches asks and tells until the hub has nothing else to answer.
fn watched(side: Side, case: &Case, told: usize, errors: usize) -> Value {
    let (port, asked) = hub(case.replies.clone());
    let mut child = side.start(&case.arguments, &place(case, port));
    let out = lines(child.stdout.take().unwrap());
    let error = lines(child.stderr.take().unwrap());
    let take = |from: &Receiver<String>, many: usize| -> Vec<String> {
        (0..many)
            .map(|_| from.recv_timeout(PATIENCE).unwrap())
            .map(|line| line.replace(&port.to_string(), "{port}"))
            .collect()
    };
    let asked: Vec<Value> = (0..case.replies.len())
        .map(|_| asked.recv_timeout(PATIENCE).unwrap())
        .collect();
    let (told, errors) = (take(&out, told), take(&error, errors));
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(out.try_iter().count(), 0);
    json!({ "asked": asked, "told": told, "errors": errors })
}

const TWO: &str = r##"{"items":[{"id":"0a1b2c3d-0000-4000-8000-00000000000a","revision":2,"route":"inbox?case=1&x=ñ","url":"old","z":1},{"id":"0a1b2c3d-0000-4000-8000-00000000000b","revision":1,"delivery_id":"d","route":""}]}"##;
const ONE: &str = r#"{"items":[{"id":"0a1b2c3d-0000-4000-8000-00000000000a","revision":2,"delivery_id":"e","route":"inbox"}]}"#;

#[test]
fn a_terminal_watches_as_1_0_3() {
    let refused = (500, r#"{"detail":"Ocupado"}"#);
    let cases = [
        // The same notices again are not told twice; the second time one of them is gone.
        (case(["watch"], vec![(200, TWO), (200, ONE)]), 3, 0),
        // One that could not be told as shown is told first of all the next time.
        (
            case(
                ["watch", "--ack"],
                vec![(200, ONE), refused, (200, "{}"), (200, ONE), (200, "{}")],
            ),
            1,
            1,
        ),
        (case(["watch"], vec![refused, (200, TWO)]), 2, 1),
    ];
    std::thread::scope(|scope| {
        for (case, told, errors) in &cases {
            scope.spawn(move || {
                let sides = [Side::Theirs, Side::Ours]
                    .map(|side| scope.spawn(move || watched(side, case, *told, *errors)));
                let [theirs, ours] = sides.map(|side| side.join().unwrap());
                assert_eq!(ours, theirs, "{:?}", case.arguments);
            });
        }
    });
}
