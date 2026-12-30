//! The server of this hub and the one of 1.0.3, both listening, get the same requests. It needs
//! `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Folder, item, items, plain, saved, steps};
use hmac::{Hmac, Mac};
use hub_core::store::Store;
use hub_js::{JsValue, parse, stringify};
use hub_memory::data::{js, string};
use sha2::Sha256;

const SECRET: &str = "a secret of the tests, long enough";
const BOOTSTRAP: &str = "bootstrap of the tests";
const UPDATE: &str = "update secret of the tests";
const ORIGIN: &str = "http://localhost:5173";
/// The headers that are compared.
const SEEN: [&str; 14] = [
    "access-control-allow-credentials",
    "access-control-allow-headers",
    "access-control-allow-methods",
    "access-control-allow-origin",
    "access-control-expose-headers",
    "allow",
    "cache-control",
    "content-disposition",
    "content-length",
    "content-type",
    "etag",
    "location",
    "retry-after",
    "vary",
];

fn console(console: &Path) {
    std::fs::create_dir_all(console.join("assets/deep")).unwrap();
    let files = [
        ("index.html", "<!doctype html><title>Agent Hub</title>"),
        ("assets/app-1a2b.js", "console.log(\"ñ\")"),
        ("assets/app-1a2b.css", "body { color: red }"),
        ("assets/el logo.svg", "<svg/>"),
        ("assets/deep/data.json", "{}"),
        ("assets/font.woff2", "font"),
        ("assets/empty.txt", ""),
    ];
    for (name, content) in files {
        std::fs::write(console.join(name), content).unwrap();
    }
}

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn unchunked(mut rest: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(end) = rest.windows(2).position(|pair| pair == b"\r\n") {
        let size = std::str::from_utf8(&rest[..end]).unwrap();
        let size = usize::from_str_radix(size, 16).unwrap();
        body.extend_from_slice(&rest[end + 2..end + 2 + size]);
        rest = &rest[end + 4 + size..];
    }
    body
}

/// `open` does not wait for the end of the answer.
fn send(port: u16, request: &[u8], open: bool) -> Answer {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    // One that answers before it reads everything may close first.
    let _ = stream.write_all(request);
    let mut answer = Vec::new();
    let mut piece = [0; 64 * 1024];
    let head = |answer: &[u8]| answer.windows(4).position(|end| end == b"\r\n\r\n");
    loop {
        match stream.read(&mut piece) {
            Ok(0) | Err(_) => break,
            Ok(read) => answer.extend_from_slice(&piece[..read]),
        }
        if open && head(&answer).is_some() {
            let _ = stream.shutdown(Shutdown::Both);
            break;
        }
    }
    let end = head(&answer).unwrap_or_else(|| {
        let asked = String::from_utf8_lossy(&request[..request.len().min(200)]);
        panic!("no answer to {asked}")
    });
    let head = String::from_utf8(answer[..end].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let headers = lines.map(|line| line.split_once(':').unwrap());
    let headers = headers.map(|(name, value)| (name.to_lowercase(), value.trim().to_owned()));
    let headers: Vec<_> = headers.collect();
    let chunked = headers.contains(&("transfer-encoding".to_owned(), "chunked".to_owned()));
    let body = &answer[end + 4..];
    Answer {
        status: status.parse().unwrap(),
        headers,
        body: if chunked {
            unchunked(body)
        } else {
            body.to_vec()
        },
    }
}

/// One of the two servers.
struct Side {
    port: u16,
    folder: String,
    saved: HashMap<String, String>,
    /// The person has the name of the account that runs the tests.
    person: Vec<(String, &'static str)>,
}

impl Side {
    fn new(port: u16, folder: &Path) -> Self {
        let given = [
            ("bootstrap", BOOTSTRAP),
            ("update", UPDATE),
            ("origin", ORIGIN),
        ];
        let given = given.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let folder = folder.to_str().unwrap().to_owned();
        let mut side = Self {
            port,
            folder,
            saved: given.into(),
            person: Vec::new(),
        };
        let credential = std::fs::read_to_string(side.credential()).unwrap();
        side.saved.insert("memory".to_owned(), credential);
        side
    }

    fn credential(&self) -> PathBuf {
        Path::new(&self.folder).join("memory/secrets/memory-mcp")
    }

    fn filled(&self, value: &JsValue) -> JsValue {
        let mut text = stringify(value);
        for (name, saved) in &self.saved {
            let saved = stringify(&js(saved.as_str()));
            text = text.replace(&format!("{{{{{name}}}}}"), saved.trim_matches('"'));
        }
        parse(&text).unwrap()
    }

    fn ask(&mut self, step: &JsValue) -> String {
        let step = self.filled(step);
        let what = string(Some(item(&step, 0))).unwrap();
        let (body, more) = (item(&step, 1), item(&step, 2));
        let port = self.port;
        let mut head =
            format!("{what} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
        let mut content = Vec::new();
        let mut header = |name: &str, value: &str| {
            head.push_str(&format!("{name}: {value}\r\n"));
        };
        match body {
            JsValue::Null => {}
            // As it is written.
            JsValue::String(text) => content = text.to_string_lossy().into_bytes(),
            JsValue::Number(size) => content = vec![b' '; *size as usize],
            body => {
                header("Content-Type", "application/json");
                content = stringify(body).into_bytes();
            }
        }
        if !content.is_empty() {
            header("Content-Length", &content.len().to_string());
        }
        if let Some(session) = string(more.get("as")) {
            let session = self.saved.get(&session).unwrap();
            header("Authorization", &format!("Bearer {session}"));
        }
        if let Some(JsValue::Object(headers)) = more.get("headers") {
            for (name, value) in headers {
                header(&name.to_string_lossy(), &string(Some(value)).unwrap());
            }
        }
        head.push_str("\r\n");
        let request = [head.into_bytes(), content].concat();
        let answer = send(port, &request, more.get("open").is_some());
        self.seen(&what, answer, more)
    }

    fn seen(&mut self, what: &str, answer: Answer, more: &JsValue) -> String {
        let text = String::from_utf8(answer.body);
        let mut text = text.unwrap_or_else(|binary| STANDARD.encode(binary.into_bytes()));
        if let Ok(value) = parse(&text) {
            let kept = saved(&value, more);
            let whole = kept.iter().all(|(_, value)| !value.is_empty());
            assert!(whole, "{what} answered {text}");
            self.saved.extend(kept);
            if let Some(only) = string(more.get("only")) {
                text = common::at(&value, &only);
                if let Some(promised) = string(more.get("is")) {
                    assert_eq!(text, promised, "{what}");
                }
            }
        }
        let mut seen = answer.status.to_string();
        // 1.0.3 answers the tools of the memory without the headers for other pages.
        let tools = what.contains("/api/memory/mcp");
        let shared = |name: &str| name == "vary" || name.starts_with("access-control-");
        for name in SEEN.into_iter().filter(|name| !tools || !shared(name)) {
            let found = answer.headers.iter().filter(|(own, _)| own == name);
            // The lengths of what is different in every run.
            for (_, value) in
                found.filter(|_| name != "content-length" || more.get("size").is_some())
            {
                seen.push_str(&format!("\n{name}: {value}"));
            }
        }
        seen = format!("{seen}\n{text}");
        // The short names of Windows have a letter that the address of a file encodes.
        let encoded = self.folder.replace('~', "%7E").replace('\\', "/");
        for (value, name) in [
            (&self.folder, "FOLDER"),
            (&encoded, "FOLDER"),
            (&format!("127.0.0.1:{}", self.port), "ADDRESS"),
        ] {
            seen = seen.replace(value.as_str(), name);
        }
        for (value, name) in &self.person {
            seen = seen.replace(value, name);
        }
        seen
    }

    /// Enters as the app does, once the memory is open: until then the hub says that it is not
    /// ready.
    fn enter(&mut self) {
        let step = r#"["POST /api/auth/desktop-session",null,{"as":"bootstrap","save":{"owner":"/access_token","email":"/user/email","name":"/user/full_name"}}]"#;
        self.ask(&parse(step).unwrap());
        let ready = parse(r#"["GET /api/memory/status",null,{"as":"owner"}]"#).unwrap();
        let ready = self.ask(&ready);
        assert!(
            ready.starts_with("200") && ready.contains("\"ready\":true"),
            "{ready}"
        );
        let (email, name) = (&self.saved["email"], &self.saved["name"]);
        self.person = vec![
            (format!("\"{email}\""), "\"EMAIL\""),
            (
                format!("\"full_name\":\"{name}\""),
                "\"full_name\":\"NAME\"",
            ),
        ];
    }
}

/// One of the two programs, as the app starts it, without others at hand.
struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn ours() -> Command {
    Command::new(env!("CARGO_BIN_EXE_agenthub-core"))
}

fn theirs() -> Command {
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    let node = String::from_utf8(node.stdout).unwrap();
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let mut server = Command::new(node.trim());
    server.arg(repository.join("packages/core/dist/server.js"));
    server
}

impl Program {
    fn command(mut server: Command, folder: &Path, console: &Path, port: u16) -> Command {
        let temporary = folder.join("tmp");
        std::fs::create_dir_all(&temporary).unwrap();
        server.env_clear();
        // Windows does not start a program without it.
        server.envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)));
        for name in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
            server.env(name, folder);
        }
        for name in ["TMPDIR", "TEMP", "TMP", "PATH"] {
            server.env(name, &temporary);
        }
        // 1.0.3 asks PowerShell whether somebody has a file open.
        if let Some(root) = std::env::var_os("SystemRoot").filter(|_| cfg!(windows)) {
            let shell = Path::new(&root).join("System32/WindowsPowerShell/v1.0");
            server.env(
                "PATH",
                std::env::join_paths([temporary.clone(), shell]).unwrap(),
            );
        }
        for name in ["TZ", "LC_ALL", "AGENTHUB_BACKUP_AUTH_KEY"] {
            server.envs(std::env::var_os(name).map(|value| (name, value)));
        }
        server
            .env("AGENTHUB_HUB_PORT", port.to_string())
            .env("AGENTHUB_LOCAL_MODE", "1")
            .env("AGENTHUB_DATABASE_PATH", folder.join("hub.db"))
            .env("AGENTHUB_CONSOLE_DIST", console)
            .env("AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN", BOOTSTRAP)
            .env("AGENTHUB_UPDATE_DRAIN_SECRET", UPDATE)
            .env("AGENTHUB_JWT_SECRET", SECRET)
            .env("AGENTHUB_CORS_ORIGINS", ORIGIN)
            .env("AGENTHUB_MEMORY_WORKER", "0")
            .env("AGENTHUB_PROBE_RETRY_SECONDS", "0")
            .env("AGENTHUB_STDIN_LIFELINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        server
    }

    fn start(server: Command, folder: &Path, console: &Path, port: u16) -> Self {
        let mut server = Self::command(server, folder, console, port);
        let mut program = Self(server.spawn().unwrap());
        let limit = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert_eq!(program.0.try_wait().unwrap(), None, "it left");
            assert!(Instant::now() < limit, "it does not listen");
            std::thread::sleep(Duration::from_millis(20));
        }
        program
    }

    /// As when the app is gone.
    fn leave(mut self) {
        drop(self.0.stdin.take());
        let status = self.0.wait().unwrap();
        assert!(status.success(), "{status}");
    }
}

/// Where one and the other answer differently.
fn compare(asked: &JsValue, ours: Vec<String>, theirs: Vec<String>, shared: bool) -> Vec<String> {
    let (ours, theirs) = (plain(ours, shared), plain(theirs, shared));
    let mut different = Vec::new();
    for (step, (ours, theirs)) in items(asked).iter().zip(ours.iter().zip(&theirs)) {
        // What is different on purpose says how it starts here.
        let same = match string(item(step, 2).get("ours")) {
            Some(start) => ours.starts_with(&start) && !theirs.starts_with(&start),
            None => ours == theirs,
        };
        if !same {
            let asked: String = stringify(step).chars().take(400).collect();
            different.push(format!("== {asked}\n-- ours\n{ours}\n-- 1.0.3\n{theirs}"));
        }
    }
    different
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// What it answers from when it starts to when it is told to leave.
fn answers(server: Command, folder: &Path, console: &Path, asked: &JsValue) -> Vec<String> {
    let port = free_port();
    let program = Program::start(server, folder, console, port);
    let mut side = Side::new(port, folder);
    side.enter();
    let answers = items(asked).iter().map(|step| side.ask(step)).collect();
    program.leave();
    answers
}

/// The hub that a person already has, in the hands of each of the two programs.
#[test]
fn both_servers_go_on_with_what_the_other_left() {
    let pages = Folder::new("server-pages");
    console(&pages.0);
    let changes = steps("server-changes.json");
    let asked = steps("server-later.json");
    for (before, name) in [(theirs as fn() -> Command, "of-1-0-3"), (ours, "of-this")] {
        let left = Folder::new(name);
        let made = answers(before(), &left.0, &pages.0, &changes);
        for (made, change) in made.iter().zip(items(&changes)) {
            assert!(made.starts_with("20"), "{}: {made}", stringify(change));
        }
        let later = [
            (ours as fn() -> Command, "later-ours"),
            (theirs, "later-theirs"),
        ];
        let [ours, theirs] = later.map(|(server, name)| {
            let folder = Folder::new(name);
            copy(&left.0, &folder.0);
            // Twice: what the first start brings up to date stays so.
            answers(server(), &folder.0, &pages.0, &parse("[]").unwrap());
            answers(server(), &folder.0, &pages.0, &asked)
        });
        let different = compare(&asked, ours, theirs, true);
        let count = different.len();
        assert!(
            different.is_empty(),
            "{name}: {count}\n{}",
            different.join("\n")
        );
    }
}

/// Requests that wait do not hold the end of the program.
#[test]
fn it_leaves_with_requests_in_course() {
    let (pages, folder, port) = (
        Folder::new("leave-pages"),
        Folder::new("leave"),
        free_port(),
    );
    console(&pages.0);
    let program = Program::start(ours(), &folder.0, &pages.0, port);
    let mut side = Side::new(port, &folder.0);
    side.enter();
    let owner = side.saved["owner"].clone();
    let memory = side.saved["memory"].clone();
    let waiting = [
        format!("GET /api/memory/revision?since=100000 HTTP/1.1\r\nAuthorization: Bearer {owner}"),
        format!(
            "GET /api/memory/mcp HTTP/1.1\r\nAccept: text/event-stream\r\nAuthorization: {memory}"
        ),
        // Half a request.
        format!(
            "POST /api/memory/call HTTP/1.1\r\nAuthorization: Bearer {owner}\r\nContent-Length: 10"
        ),
        // One that keeps the connection for later.
        "GET /health HTTP/1.1".to_owned(),
    ];
    let waiting = waiting.map(|request| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let request = format!("{request}\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        stream
    });
    std::thread::sleep(Duration::from_millis(300));
    let asked = Instant::now();
    program.leave();
    assert!(
        asked.elapsed() < Duration::from_secs(4),
        "{:?}",
        asked.elapsed()
    );
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    drop(waiting);
}

#[cfg(unix)]
#[test]
fn it_leaves_when_the_system_asks() {
    let (pages, folder, port) = (Folder::new("end-pages"), Folder::new("end"), free_port());
    let mut program = Program::start(ours(), &folder.0, &pages.0, port);
    let mut side = Side::new(port, &folder.0);
    side.enter();
    let asked = Command::new("kill")
        .arg(program.0.id().to_string())
        .status();
    assert!(asked.unwrap().success());
    assert!(program.0.wait().unwrap().success());
}

/// The memory of 0.15.6, with a note.
fn older(folder: &Path) {
    let memory = folder.join("memory");
    std::fs::create_dir_all(memory.join("originals")).unwrap();
    let file = memory.join("memory.sqlite");
    let engine = hub_store::Engine::open(
        &file,
        hub_store::Role::Writer,
        hub_store::DEFAULT_BUSY_TIMEOUT,
    )
    .unwrap();
    let last = i64::try_from(hub_store::migrations::migration_count()).unwrap();
    let skipped: Vec<i64> = (49..=last).collect();
    engine
        .exec(
            "PRAGMA mmap_size=0;
             CREATE TABLE schema_versions (version INTEGER PRIMARY KEY, applied_at TIMESTAMP);
             BEGIN IMMEDIATE",
        )
        .unwrap();
    hub_store::migrations::apply(&engine, &skipped, &mut || Ok(())).unwrap();
    engine
        .exec(
            "COMMIT;
             INSERT INTO entities(id,kind,title,data) VALUES
             ('00000000-0000-4000-8000-000000000001','note','de antes','{}')",
        )
        .unwrap();
}

/// What the desktop reads, checked as it does: the state of the upgrade, or none when it ended.
fn upgrading(port: u16) -> Option<JsValue> {
    let request =
        format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let answer = send(port, request.as_bytes(), false);
    assert_eq!(answer.status, 200);
    let body = parse(&String::from_utf8(answer.body).unwrap()).unwrap();
    assert_eq!(body.get("service"), Some(&js("agenthub-control-plane")));
    let state = body.get("upgrade")?.clone();
    let mut mac = Hmac::<Sha256>::new_from_slice(BOOTSTRAP.as_bytes()).unwrap();
    mac.update(stringify(&state).as_bytes());
    let proof = format!("{:x}", mac.finalize().into_bytes());
    assert_eq!(body.get("proof"), Some(&js(proof)));
    assert_eq!(body.get("status"), Some(&js("upgrading")));
    Some(state)
}

/// The state without what depends on the moment.
/// 1.0.3 asks PowerShell who has the data and waits five seconds, less than its first start may
/// take: then it only says that it could not tell.
fn told(text: String) -> String {
    let unsure = "No se pudo comprobar el acceso exclusivo a tus datos. Revisá los permisos y \
                  volvé a intentarlo.";
    let used = "Tus datos están en uso. Cerrá el proceso que los está usando y volvé a intentarlo.";
    match cfg!(windows) {
        true => text.replace(unsure, used),
        false => text,
    }
}

fn settled(state: &JsValue) -> String {
    let JsValue::Object(fields) = state else {
        panic!("{}", stringify(state))
    };
    let fields = fields.iter().map(|(name, value)| {
        let name = name.to_string_lossy();
        let moment = ["revision", "elapsed", "pid"].contains(&&*name);
        let value = if moment { js(0.0) } else { value.clone() };
        (name.as_str().into(), value)
    });
    stringify(&JsValue::Object(fields.collect()))
}

/// The person comes from 0.15: the program answers from the start, waits while another one has
/// the data, and goes on when it is asked to.
#[test]
fn both_servers_bring_the_data_of_an_earlier_version() {
    let pages = Folder::new("upgrade-pages");
    console(&pages.0);
    let seen = [
        (ours as fn() -> Command, "upgrade-ours"),
        (theirs, "upgrade-theirs"),
    ]
    .map(|(server, name)| {
        std::thread::spawn({
            let pages = pages.0.clone();
            move || upgraded(server(), &Folder::new(name).0, &pages)
        })
    });
    let [ours, theirs] = seen.map(|seen| seen.join().unwrap());
    assert_eq!(ours, theirs);
}

fn upgraded(server: Command, folder: &Path, pages: &Path) -> Vec<String> {
    older(folder);
    let used = rusqlite::Connection::open(folder.join("memory/memory.sqlite")).unwrap();
    let query = "SELECT count(*) FROM entities";
    let rows: i64 = used.query_row(query, [], |row| row.get(0)).unwrap();
    assert_eq!(rows, 1);
    let port = free_port();
    let program = Program::start(server, folder, pages, port);
    let limit = Instant::now() + Duration::from_secs(90);
    let mut seen = Vec::new();
    let mut revision = 0.0;
    let refused = loop {
        let state = upgrading(port).unwrap();
        let Some(JsValue::Number(next)) = state.get("revision").cloned() else {
            panic!("{}", stringify(&state))
        };
        assert!(next >= revision);
        revision = next;
        if state.get("error") != Some(&JsValue::Null) {
            break state;
        }
        assert!(Instant::now() < limit, "{}", stringify(&state));
        std::thread::sleep(Duration::from_millis(50));
    };
    seen.push(settled(&refused));
    let ask = |line: &str, token: &str| {
        let request = format!(
            "{line} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let answer = send(port, request.as_bytes(), false);
        let named = |name: &str| {
            let found = answer.headers.iter().find(|(own, _)| own == name);
            found.map_or("", |(_, value)| value.as_str())
        };
        let headers = [
            "content-type",
            "cache-control",
            "connection",
            "retry-after",
            "x-agenthub-draining",
            "x-agenthub-upgrading",
        ];
        let headers = headers.map(named).join("|");
        let body = String::from_utf8(answer.body).unwrap();
        format!("{line} {token} {} {headers} {body}", answer.status)
    };
    let retry = "POST /api/internal/upgrade-retry";
    seen.push(ask("GET /api/servers", BOOTSTRAP));
    seen.push(ask("POST /health", BOOTSTRAP));
    seen.push(ask("GET /", ""));
    seen.push(ask(retry, "other"));
    seen.push(ask(retry, ""));
    seen.push(ask("GET /api/internal/upgrade-retry", BOOTSTRAP));
    let settled = settled(&upgrading(port).unwrap());
    let mut seen: Vec<String> = seen.into_iter().map(told).collect();
    assert_eq!(told(settled), seen[0]);
    drop(used);
    seen.push(ask(retry, BOOTSTRAP));
    assert!(seen.last().unwrap().contains(" 202 "), "{seen:?}");
    // 1.0.3 closes its door before it opens the other one.
    while TcpStream::connect(("127.0.0.1", port)).is_err()
        || std::panic::catch_unwind(|| upgrading(port)).map_or(true, |state| state.is_some())
    {
        assert!(Instant::now() < limit);
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut side = Side::new(port, folder);
    side.enter();
    program.leave();
    let memory = rusqlite::Connection::open(folder.join("memory/memory-v1.sqlite")).unwrap();
    let query = "SELECT title FROM entities WHERE kind='note'";
    seen.push(memory.query_row(query, [], |row| row.get(0)).unwrap());
    seen
}

/// Without a token for Jira, the tasks come through the Atlassian server of the catalog.
#[test]
fn both_servers_read_the_same_from_jira() {
    let pages = Folder::new("jira-pages");
    console(&pages.0);
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/atlassian.mjs");
    let mut atlassian = Command::new("node");
    let mut atlassian = Atlassian(
        atlassian
            .arg(script)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut port = String::new();
    let output = atlassian.0.stdout.take().unwrap();
    BufReader::new(output).read_line(&mut port).unwrap();
    let base = format!("http://127.0.0.1:{}", port.trim());

    let owner = r#"{"as":"owner"}"#;
    let sync = |project: &str| {
        format!(
            r#"["POST /api/memory/call",{{"operation":"sync_tasks","input":{{"project_id":"{project}"}}}},{owner}]"#
        )
    };
    let agent_sync = r#"["POST /api/memory/mcp",{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sync_tasks","arguments":{"project_id":"{{faro}}"},"_meta":{"agenthub/agent":{"agent_id":"{{agent}}","cli_kind":"claude_code","client":"test","session_id":"session-0001","cwd":"/synthetic"}}}},{"headers":{"Authorization":"{{memory}}","Accept":"application/json, text/event-stream"}}]"#;
    let rule = |scope: &str, kind: &str, id: &str, state: &str| {
        format!(
            r#"["PUT /api/policy/rules",{{{scope},"resource_type":"{kind}","resource_id":"{id}","state":"{state}"}},{owner}]"#
        )
    };
    let (person, client) = (
        r#""scope":"user""#,
        r#""scope":"client","scope_id":"{{agent}}""#,
    );
    let mut asked = vec![
        // They read Jira on their own.
        format!(r#"["PUT /api/modules/assistants",{{"enabled":false}},{owner}]"#),
        sync("{{none}}").replace("{{none}}", "00000000-0000-4000-8000-000000000001"),
        r#"["POST /api/memory/call",{"operation":"create_entity","input":{"kind":"project","title":"Faro","data":{"jira_project_key":"FARO","jira_site_url":"https://acme.atlassian.net"}}},{"as":"owner","save":{"faro":"/id"}}]"#.to_owned(),
        r#"["POST /api/memory/call",{"operation":"create_entity","input":{"kind":"project","title":"Libre","data":{"jira_project_key":"LIBRE"}}},{"as":"owner","save":{"free":"/id"}}]"#.to_owned(),
        r#"["POST /api/memory/call",{"operation":"create_entity","input":{"kind":"project","title":"Mal","data":{"jira_project_key":"no sirve"}}},{"as":"owner"}]"#.to_owned(),
        sync("{{faro}}"),
        format!(r#"["POST /api/catalog/servers",{{"slug":"rovo","display_name":"Rovo","transport":"http","url":"{base}/pages"}},{{"as":"owner","save":{{"rovo":"/id"}}}}]"#),
        sync("{{faro}}"),
        r#"["POST /api/catalog/servers/{{rovo}}/probe",null,{"as":"owner","save":{"search":"/tools/0/id"}}]"#.to_owned(),
        r#"["POST /api/machines/enroll",{"hostname":"mac-uno","os":"darwin","daemon_version":"1.0.3"},{"as":"owner","save":{"daemon":"/token","machine":"/machine/id"}}]"#.to_owned(),
        r#"["POST /api/machines/{{machine}}/agents",{"agents":[{"cli_kind":"claude_code","cli_version":"2.1","config_path":"/h/.claude.json"}]},{"as":"daemon"}]"#.to_owned(),
        r#"["GET /api/machines",null,{"as":"owner","save":{"agent":"/0/agents/0/id"}}]"#.to_owned(),
        sync("{{faro}}"),
        sync("{{free}}"),
        agent_sync.to_owned(),
        agent_sync.replace("{{agent}}", "00000000-0000-4000-8000-000000000002"),
    ];
    let listed = r#"["POST /api/memory/call",{"operation":"list_tasks","input":{"limit":200}},{"as":"owner"}]"#;
    asked.push(listed.to_owned());
    // Off for the client, for the person and for everybody.
    for (scope, off) in [
        (client, "off"),
        (client, "inherit"),
        (person, "off"),
        (person, "inherit"),
    ] {
        for (kind, id) in [("mcp_tool", "{{search}}"), ("mcp_server", "{{rovo}}")] {
            asked.extend([
                rule(scope, kind, id, off),
                sync("{{faro}}"),
                agent_sync.to_owned(),
            ]);
        }
    }
    for module in ["mcp", "connections"] {
        for on in ["false", "true"] {
            asked.push(format!(
                r#"["PUT /api/modules/{module}",{{"enabled":{on}}},{owner}]"#
            ));
            asked.push(sync("{{faro}}"));
        }
    }
    let modes = [
        "two-sites",
        "same-site-twice",
        "no-sites",
        "other-site",
        "no-scope",
        "no-scopes",
        "strange-sites",
        "sites-not-a-list",
        "sites-denied",
        "sites-broken",
        "empty",
        "full-without-cursor",
        "small-page-full",
        "total-reached",
        "total-missing",
        "null-total",
        "no-cursor",
        "contradictory",
        "repeated",
        "strange-cursor",
        "warned",
        "no-warnings",
        "not-issues",
        "denied-code",
        "denied-status",
        "denied-text",
        "denied-word",
        "similar-word",
        "failed",
        "not-json",
        "structured",
        "one-tool",
    ];
    for mode in modes {
        asked.extend([
            format!(
                r#"["PATCH /api/catalog/servers/{{{{rovo}}}}",{{"url":"{base}/{mode}"}},{owner}]"#
            ),
            format!(r#"["POST /api/catalog/servers/{{{{rovo}}}}/probe",null,{owner}]"#),
            sync("{{faro}}"),
            sync("{{free}}"),
        ]);
    }
    asked.extend([
        format!(r#"["PATCH /api/catalog/servers/{{{{rovo}}}}",{{"url":"{base}/pages"}},{owner}]"#),
        format!(r#"["POST /api/catalog/servers/{{{{rovo}}}}/probe",null,{owner}]"#),
        format!(
            r#"["PATCH /api/catalog/servers/{{{{rovo}}}}",{{"url":"http://127.0.0.1:1/"}},{owner}]"#
        ),
        sync("{{faro}}"),
        sync("{{faro}}"),
        listed.to_owned(),
        r#"["GET /api/audit/tool-calls?limit=500",null,{"as":"owner"}]"#.to_owned(),
    ]);
    let asked = parse(&format!("[{}]", asked.join(","))).unwrap();
    let programs = [
        (ours as fn() -> Command, "jira-ours"),
        (theirs, "jira-theirs"),
    ];
    let seen = programs.map(|(server, name)| {
        let (asked, pages) = (asked.clone(), pages.0.clone());
        std::thread::spawn(move || answers(server(), &Folder::new(name).0, &pages, &asked))
    });
    let [ours, theirs] = seen.map(|seen| in_any_order(seen.join().unwrap()));
    let read = theirs.iter().filter(|seen| seen.contains("FARO-3")).count();
    assert!(read > 0);
    let different = compare(&asked, ours, theirs, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}

/// The tasks and the calls of the same instant come in any order.
fn in_any_order(answers: Vec<String>) -> Vec<String> {
    let one = |answer: String| {
        let (_, body) = answer.rsplit_once('\n').unwrap();
        let body = parse(body).unwrap_or(JsValue::Null);
        let rows = body.get("items").unwrap_or(&body);
        let JsValue::Array(rows) = rows else {
            return answer;
        };
        let fields = [
            "external_key",
            "title",
            "status",
            "external_url",
            "due_at",
            "project_title",
            "last_event",
            "server_slug",
            "tool_name",
            "decision",
            "error",
            "principal",
            "agent_instance_id",
        ];
        let row = |row: &JsValue| {
            let of = |field| row.get(field).map(stringify).unwrap_or_default();
            // The reason of a failed connection is longer here.
            let text = fields.map(of).join(" ");
            text.replace("fetch failed: no se pudo conectar", "fetch failed")
        };
        let mut rows: Vec<String> = rows.iter().map(row).collect();
        rows.sort();
        rows.join("\n")
    };
    answers.into_iter().map(one).collect()
}

struct Atlassian(Child);

impl Drop for Atlassian {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Closing with the rest of the body unread would reset the connection.
#[test]
fn what_is_too_large_is_refused_with_an_answer() {
    let (pages, folder) = (Folder::new("large-pages"), Folder::new("large"));
    console(&pages.0);
    let port = free_port();
    let program = Program::start(ours(), &folder.0, &pages.0, port);
    let body = vec![b' '; 8 * 1024 * 1024];
    for path in ["/api/auth/login", "/api/nothing", "/api/auth/me"] {
        for _ in 0..8 {
            let head = format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            let answer = send(port, &[head.as_bytes(), &body].concat(), false);
            let expected = if path.ends_with("login") { 413 } else { 404 };
            assert_eq!(answer.status, expected, "{path}");
        }
    }
    let nameless = send(port, b"GET /health HTTP/1.1\r\n\r\n", false);
    assert_eq!((nameless.status, nameless.body.len()), (400, 0));
    let old = send(port, b"GET /health HTTP/1.0\r\n\r\n", false);
    assert_eq!(old.status, 200);
    program.leave();
}

/// While the app restarts, the program that leaves and the one that arrives may write at once.
#[test]
fn two_programs_write_in_the_same_database() {
    let folder = Folder::new("two-writers");
    let file = folder.0.join("hub.db");
    let stores = [(); 2].map(|()| Store::open(&file).unwrap());
    let turn = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for (program, store) in stores.iter().enumerate() {
            let turn = &turn;
            scope.spawn(move || {
                turn.wait();
                for number in 0..200 {
                    let key = format!("setting-{program}-{number}");
                    let done = store.work(|sql| {
                        let servers = sql.all_servers()?;
                        sql.set_setting(&key, &servers.len().to_string())
                    });
                    done.unwrap();
                }
            });
        }
    });
    let count = rusqlite::Connection::open(&file).unwrap();
    let query = "SELECT count(*) FROM app_settings WHERE key LIKE 'setting-%'";
    let count: i64 = count.query_row(query, [], |row| row.get(0)).unwrap();
    assert_eq!(count, 400);
}

/// The desktop shows what the program says when it does not start.
#[test]
fn it_says_why_it_does_not_start() {
    let (pages, folder) = (Folder::new("why-pages"), Folder::new("why"));
    let said = |server: Command, name: &str, port, change: fn(&mut Command)| {
        let mut server = Program::command(server, &folder.0.join(name), &pages.0, port);
        // Its input ends at once here.
        server.env_remove("AGENTHUB_STDIN_LIFELINE");
        change(&mut server);
        let output = server.output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let line = |text: String| {
        let line = text.lines().find(|line| line.starts_with("[core] error"));
        line.map(str::to_owned)
    };
    let here = line(said(ours(), "ours", port, |_| {}));
    assert!(here.is_some());
    assert_eq!(here, line(said(theirs(), "theirs", port, |_| {})));

    let without = said(ours(), "without", port, |server| {
        server.env_remove("AGENTHUB_JWT_SECRET");
    });
    assert_eq!(without, "[core] error: falta AGENTHUB_JWT_SECRET\n");
    let strange = said(ours(), "strange", port, |server| {
        server.env("AGENTHUB_HUB_PORT", "70000");
    });
    assert_eq!(strange, "[core] error: AGENTHUB_HUB_PORT no es un puerto\n");
    assert!(!folder.0.join("without/hub.db").exists());
}

/// The interface works, and says that the memory does not, until it opens.
#[test]
fn it_attends_while_the_memory_does_not_open() {
    let (pages, folder, port) = (Folder::new("shut-pages"), Folder::new("shut"), free_port());
    console(&pages.0);
    let broken = folder.0.join("memory/memory-v1.sqlite");
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(&broken, "not a database".repeat(400)).unwrap();
    let _program = Program::start(ours(), &folder.0, &pages.0, port);
    let mut side = Side::new(port, &folder.0);
    let mut ask = |step: &str| side.ask(&parse(step).unwrap());
    let entered = ask(
        r#"["POST /api/auth/desktop-session",null,{"as":"bootstrap","save":{"owner":"/access_token"}}]"#,
    );
    assert!(entered.starts_with("200"), "{entered}");
    let status = r#"["GET /api/memory/status",null,{"as":"owner"}]"#;
    for (step, start) in [
        (r#"["GET /",null]"#, "200"),
        (r#"["GET /health",null]"#, "200"),
        (r#"["GET /api/catalog/servers",null,{"as":"owner"}]"#, "200"),
        (status, "200"),
        (r#"["GET /api/memory/revision",null,{"as":"owner"}]"#, "503"),
        (
            r#"["POST /api/memory/call",{"operation":"list_entities"},{"as":"owner"}]"#,
            "503",
        ),
        (
            r#"["POST /api/memory/mcp",{"jsonrpc":"2.0","id":1,"method":"tools/list"},{"headers":{"Authorization":"{{memory}}","Accept":"application/json, text/event-stream"}}]"#,
            "503",
        ),
        (
            r#"["PUT /api/modules/skills",{"enabled":false},{"as":"owner"}]"#,
            "200",
        ),
    ] {
        let answer = ask(step);
        assert!(answer.starts_with(start), "{step}: {answer}");
    }
    assert!(ask(status).contains("\"ready\":false"));
    // Without a restart.
    std::fs::remove_file(&broken).unwrap();
    assert!(ask(status).contains("\"ready\":true"));
}

/// Neither a value deeper than what is accepted, nor the deepest one, ends the program.
#[test]
fn a_very_deep_value_is_only_an_answer() {
    let (pages, folder, port) = (Folder::new("deep-pages"), Folder::new("deep"), free_port());
    let _program = Program::start(ours(), &folder.0, &pages.0, port);
    let mut side = Side::new(port, &folder.0);
    side.enter();
    let json = "\"Content-Type\":\"application/json\"";
    let owner = format!("{{\"as\":\"owner\",\"headers\":{{{json}}}}}");
    let tools = format!(
        "{{\"headers\":{{{json},\"Authorization\":\"{{{{memory}}}}\",\
         \"Accept\":\"application/json, text/event-stream\"}}}}"
    );
    for depth in [hub_js::MAX_DEPTH - 8, hub_js::MAX_DEPTH + 1, 400_000] {
        let deep = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let call = format!(r#"{{"operation":"create_entity","input":{{"data":{deep}}}}}"#);
        let tool = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"create_entity","arguments":{{"data":{deep}}}}}}}"#
        );
        for (what, body, more) in [
            ("POST /api/auth/login", &deep, &owner),
            ("POST /api/memory/call", &call, &owner),
            ("POST /api/memory/mcp", &tool, &tools),
        ] {
            let body = stringify(&js(body.as_str()));
            let step = parse(&format!("[\"{what}\",{body},{more}]")).unwrap();
            let answer = side.ask(&step);
            let code = &answer[..3];
            assert!(
                ["200", "400", "422"].contains(&code),
                "{what} {depth}: {answer}"
            );
        }
        let alive = side.ask(&parse(r#"["GET /health",null]"#).unwrap());
        assert!(alive.starts_with("200"), "{depth}: {alive}");
    }
}

#[test]
fn both_servers_answer_the_same() {
    let pages = Folder::new("server-console");
    console(&pages.0);
    let asked = steps("server-steps.json");
    let programs = [(ours(), "server-ours"), (theirs(), "server-theirs")];
    let [ours, theirs] =
        programs.map(|(server, name)| answers(server, &Folder::new(name).0, &pages.0, &asked));
    let different = compare(&asked, ours, theirs, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}
