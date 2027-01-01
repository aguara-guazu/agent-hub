//! The server of this hub and the one of 1.0.3, both listening, get the same requests. It needs
//! `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
#[cfg(unix)]
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{Folder, item, items, plain, saved, steps};
use hmac::{Hmac, Mac};
use hub_core::store::Store;
#[cfg(unix)]
use hub_gateway::native_process::{Inspection, inspect_native_process};
use hub_js::{JsValue, parse, stringify};
use hub_memory::data::{js, string};
use regress::Regex;
use serde_json::{Value, json};
use sha2::Sha256;

const SECRET: &str = "a secret of the tests, long enough";
const BOOTSTRAP: &str = "bootstrap of the tests";
const UPDATE: &str = "update secret of the tests";
const ORIGIN: &str = "http://localhost:5173";
/// The headers that are compared.
const SEEN: [&str; 15] = [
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
    "x-agenthub-draining",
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
    /// A call of the tools that does not end.
    held: Option<TcpStream>,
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
            held: None,
        };
        // It listens before the memory is open.
        let limit = Instant::now() + Duration::from_secs(60);
        let credential = loop {
            match std::fs::read_to_string(side.credential()) {
                Ok(credential) if !credential.is_empty() => break credential,
                read => assert!(Instant::now() < limit, "no credential: {read:?}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        };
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
        if let Some(change) = what.strip_prefix("SQL ") {
            let memory = self.databases();
            let changed = memory.execute(change, []).unwrap();
            // What is only cleaned depends on the time that each took.
            let is_told = !change.starts_with("DELETE");
            return format!("SQL {}", if is_told { changed } else { 0 });
        }
        match &*what {
            "HOLD" => {
                self.held = Some(self.hold());
                return what;
            }
            "DROP" => {
                self.held = None;
                // The server knows once it reads the end of the connection.
                std::thread::sleep(Duration::from_millis(200));
                return what;
            }
            _ => {}
        }
        if let Some(query) = what.strip_prefix("ROWS ") {
            return self.rows(query);
        }
        if let Some(query) = what.strip_prefix("WAIT ") {
            let limit = Instant::now() + Duration::from_secs(60);
            while self.rows(query) != "Integer(1)" && Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(20));
            }
            return self.rows(query);
        }
        if what == "MEANWHILE" {
            // The second one is asked while the first one waits.
            let [first, second] = [0, 1].map(|at| item(item(&step, 1), at).clone());
            let (port, request) = (self.port, self.request(&first));
            let waiting = std::thread::spawn(move || send(port, &request, false));
            let reaches = if cfg!(windows) { 1_500 } else { 300 };
            std::thread::sleep(Duration::from_millis(reaches));
            let second = self.ask(&second);
            let changed = Instant::now();
            let waiting = waiting.join().unwrap();
            let late = changed.elapsed() > Duration::from_secs(2);
            let first = self.seen(&what, waiting, item(&first, 2));
            return format!("{first}\n{second}\nlate: {late}");
        }
        let (more, port) = (item(&step, 2), self.port);
        let request = self.request(&step);
        let limit = Instant::now() + Duration::from_secs(60);
        loop {
            let answer = send(port, &request, more.get("open").is_some());
            let body = String::from_utf8_lossy(&answer.body);
            let awaited = string(more.get("until"))
                .is_none_or(|state| body.contains(&format!("\"state\":\"{state}\"")));
            // Some work of the hub is under way. Whoever updates asks again too.
            let busy = r#"{"ok":false,"reasons":[{"code":"jobs_nonresumable""#;
            let still = more.get("idle").is_some() && !body.contains(r#""jobs_nonresumable":0,"#);
            let awaited =
                awaited && !still && !(more.get("save").is_some() && body.starts_with(busy));
            if awaited || Instant::now() > limit {
                return self.seen(&what, answer, more);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// What is sent for a step.
    fn request(&self, step: &JsValue) -> Vec<u8> {
        let what = string(Some(item(step, 0))).unwrap();
        let (body, more) = (item(step, 1), item(step, 2));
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
        [head.into_bytes(), content].concat()
    }

    fn hold(&self) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let (port, memory) = (self.port, &self.saved["memory"]);
        let request = format!(
            "GET /api/memory/mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: \
             text/event-stream\r\nAuthorization: {memory}\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).unwrap();
        assert!(stream.read(&mut [0; 16]).unwrap() > 0);
        stream
    }

    /// The one of the memory, and with it the one of the hub.
    fn databases(&self) -> rusqlite::Connection {
        let folder = Path::new(&self.folder);
        let memory = rusqlite::Connection::open(folder.join("memory/memory-v1.sqlite")).unwrap();
        let hub = folder.join("hub.db");
        let hub = hub.to_str().unwrap();
        memory.execute("ATTACH DATABASE $1 AS hub", [hub]).unwrap();
        memory
    }

    /// One in each line.
    fn rows(&self, query: &str) -> String {
        let memory = self.databases();
        let mut rows = memory.prepare(query).unwrap();
        let columns = rows.column_count();
        let read = rows.query_map([], |row| {
            let one = |at| {
                row.get(at)
                    .map(|value: rusqlite::types::Value| format!("{value:?}"))
            };
            let row: Result<Vec<_>, _> = (0..columns).map(one).collect();
            Ok(row?.join(" | "))
        });
        let read: Vec<String> = read.unwrap().map(Result::unwrap).collect();
        read.join("\n")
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

/// A port that this process just let go may still accept, while another of its threads starts a
/// program that has a copy of it.
fn attends(port: u16) -> bool {
    let answer = || {
        let mut stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")?;
        stream.read(&mut [0; 16])
    };
    answer().is_ok_and(|read| read > 0)
}

/// One of the two programs, as the app starts it, without others at hand.
struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Below the ports that the system gives to whoever connects, and never the same one twice: the
/// tests run at once, also those of another copy of this repository. Each one keeps the file of its
/// ports until it ends.
fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    static TAKEN: Mutex<Vec<File>> = Mutex::new(Vec::new());
    let taken = std::env::temp_dir().join("hub-test-ports");
    std::fs::create_dir_all(&taken).unwrap();
    loop {
        let turn = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = 15_000 + (std::process::id() * 37 + turn) % 15_000;
        let port = u16::try_from(port).unwrap();
        let file = File::create(taken.join(port.to_string())).unwrap();
        // Without listening on it: a program that starts meanwhile would keep it open.
        if file.try_lock().is_ok() && TcpStream::connect(("127.0.0.1", port)).is_err() {
            TAKEN.lock().unwrap().push(file);
            return port;
        }
    }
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
    let repository = Path::new(env!("AGENTHUB_REFERENCE"));
    let mut server = Command::new(node.trim());
    server.arg(repository.join("packages/core/dist/server.js"));
    server
}

/// The hub also looks where Homebrew installs, and the program of the person is not for the tests.
#[cfg(unix)]
fn stand_in(program: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(program, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Program {
    fn command(mut server: Command, folder: &Path, console: &Path, port: u16) -> Command {
        let temporary = folder.join("tmp");
        std::fs::create_dir_all(&temporary).unwrap();
        #[cfg(unix)]
        stand_in(&temporary.join("opencode"));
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
        Self::attending(Self::command(server, folder, console, port), port)
    }

    fn attending(mut server: Command, port: u16) -> Self {
        let mut program = Self(server.spawn().unwrap());
        let limit = Instant::now() + Duration::from_secs(60);
        while !attends(port) {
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
    let pages = Folder::new("end-pages");
    // Whoever leaves may ask and be gone at once, in any order.
    for gone_first in [false, true] {
        let (folder, port) = (Folder::new("end"), free_port());
        let mut program = Program::start(ours(), &folder.0, &pages.0, port);
        let mut side = Side::new(port, &folder.0);
        side.enter();
        let _held = side.hold();
        if gone_first {
            drop(program.0.stdin.take());
            std::thread::sleep(Duration::from_millis(30));
        }
        let asked = Command::new("kill")
            .arg(program.0.id().to_string())
            .status();
        assert!(asked.unwrap().success());
        let ended = program.0.wait().unwrap();
        assert!(ended.success(), "gone first: {gone_first}, {ended}");
    }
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

/// What the hook of a client of the agents sends.
fn hooked(work: &Path, agent: &str, event: &str, more: Value) -> Value {
    let mut body = json!({
        "agent_id": format!("{{{{{agent}}}}}"),
        "native_id": format!("native-{agent}"),
        "session_key": agent.repeat(8),
        "cwd": work,
        "at": "2026-12-01T10:00:00.000Z",
        "event": event,
    });
    let mut options = json!({ "as": "daemon" });
    for (name, value) in more.as_object().unwrap() {
        let into = match name.as_str() {
            "as" | "save" => &mut options,
            _ => &mut body,
        };
        into[name] = value.clone();
    }
    json!(["POST /api/memory/chat/native", body, options])
}

/// A tool that an agent uses, as the gateway passes it on.
fn called(work: &Path, agent: &str, tool: &str, input: Value, save: Value) -> Value {
    let mut arguments = input;
    arguments["session_key"] = json!(agent.repeat(8));
    let who = json!({
        "agent_id": format!("{{{{{agent}}}}}"),
        "cli_kind": "claude_code",
        "client": "test",
        "session_id": "session-0001",
        "cwd": work,
    });
    let params =
        json!({ "name": tool, "arguments": arguments, "_meta": { "agenthub/agent": who } });
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
    let headers = json!({
        "Authorization": "{{memory}}",
        "Accept": "application/json, text/event-stream",
    });
    json!(["POST /api/memory/mcp", body, { "headers": headers, "save": save }])
}

fn person(what: &str, body: Value) -> Value {
    json!([what, body, { "as": "owner" }])
}

/// Codex receives a notice through its own program, and a session ends with its process.
#[cfg(unix)]
#[test]
fn both_servers_reach_the_programs_of_the_agents() {
    use std::os::unix::fs::PermissionsExt;

    let pages = Folder::new("codex-pages");
    console(&pages.0);
    let work = Folder::new("codex-work");
    let run = |server: Command, name: &str| {
        let folder = Folder::new(name);
        let codex = folder.0.join("tmp/codex");
        std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
        let script = "#!/bin/sh\nfor word in \"$@\"; do echo \"$word\"; done >> \"$HOME/told\"\n";
        std::fs::write(&codex, script).unwrap();
        std::fs::set_permissions(&codex, PermissionsExt::from_mode(0o755)).unwrap();
        // The only other program they find.
        std::os::unix::fs::symlink("/bin/ps", folder.0.join("tmp/ps")).unwrap();
        let port = free_port();
        let _program = Program::start(server, &folder.0, &pages.0, port);
        let mut side = Side::new(port, &folder.0);
        side.enter();
        let mut seen = Vec::new();
        let mut ask = |steps: Vec<Value>| {
            for step in steps {
                seen.push(side.ask(&JsValue::from(&step)));
            }
            seen.last().unwrap().clone()
        };
        let machine = json!({ "hostname": "mac-uno", "os": "darwin", "daemon_version": "1.0.3" });
        let given = json!({ "daemon": "/token", "machine": "/machine/id" });
        let agents = json!([{ "cli_kind": "claude_code" }, { "cli_kind": "codex_cli" }]);
        let places = json!({ "clau": "/0/id", "code": "/1/id" });
        let mut alive = Command::new("sleep").arg("60").spawn().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let born = runtime.block_on(inspect_native_process(alive.id()));
        let Inspection::Running(born) = born else {
            panic!("it is running");
        };
        let process = json!({ "process_id": alive.id(), "process_started": born.started });
        let nick = |agent: &str| {
            let name = json!({ "nickname": format!("Nick {agent}") });
            called(&work.0, agent, "chat_set_nick", name, json!({}))
        };
        let stopped = json!({ "save": { "code_id": "/session/id" } });
        let channel = json!({ "name": "Uno", "task_key": "uno" });
        let mention = json!({
            "channel_id": "{{channel}}",
            "text": "Hola",
            "title": "Un hilo",
            "request_id": "r1",
            "mentions": ["{{code_id}}"],
        });
        let listed = json!({ "operation": "chat_channels", "input": {} });
        let welcomed = |when: &str| {
            let name = when.split(' ').next().unwrap();
            let set = "UPDATE chat_sessions SET bootstrap_attempts=5 WHERE id=new.id";
            json!([
                format!("SQL CREATE TRIGGER welcomed_{name} AFTER {when} BEGIN {set}; END"),
                null
            ])
        };
        ask(vec![
            json!(["POST /api/machines/enroll", machine, { "as": "owner", "save": given }]),
            json!(["POST /api/machines/{{machine}}/agents", { "agents": agents }, { "as": "daemon", "save": places }]),
            hooked(&work.0, "clau", "SessionStart", json!({})),
            nick("clau"),
            called(&work.0, "clau", "chat_create_channel", channel, json!({})),
            json!(["POST /api/memory/call", listed, { "as": "owner", "save": { "channel": "/items/0/id" } }]),
            // Only one text goes: without this, which one depends on the moment.
            welcomed("INSERT ON chat_sessions"),
            welcomed("UPDATE OF bootstrap_attempts ON chat_sessions WHEN new.bootstrap_attempts=0"),
            hooked(&work.0, "code", "SessionStart", process),
            nick("code"),
            hooked(&work.0, "code", "Stop", stopped),
            json!([
                "SQL UPDATE chat_sessions SET channel_id='{{channel}}' WHERE nickname='Nick code'",
                null
            ]),
            called(&work.0, "clau", "chat_send", mention, json!({})),
        ]);
        let limit = Instant::now() + Duration::from_secs(30);
        let told = loop {
            let told = std::fs::read_to_string(folder.0.join("told")).unwrap_or_default();
            if told.lines().count() >= 5 {
                break told;
            }
            assert!(Instant::now() < limit, "Codex was not told");
            std::thread::sleep(Duration::from_millis(50));
        };
        let agents = || called(&work.0, "clau", "chat_agents", json!({}), json!({}));
        let online = |answer: &str| answer.matches(r#"\"connection_state\":\"online\""#).count();
        assert_eq!(online(&ask(vec![agents()])), 2);
        alive.kill().unwrap();
        alive.wait().unwrap();
        let mut left = agents();
        while online(&ask(vec![left])) > 1 {
            assert!(Instant::now() < limit, "the session of Codex goes on");
            std::thread::sleep(Duration::from_millis(500));
            left = agents();
        }
        let last = seen.pop().unwrap();
        // How many times it was asked depends on the moment.
        seen.truncate(14);
        seen.extend([last, told]);
        plain(seen, false)
    };
    let (ours, theirs) = std::thread::scope(|scope| {
        let theirs = scope.spawn(|| run(theirs(), "codex-theirs"));
        (run(ours(), "codex-ours"), theirs.join().unwrap())
    });
    assert_eq!(ours, theirs);
}

/// Their hooks, their tools and what the person decides from the interface.
#[test]
fn both_servers_let_the_agents_talk() {
    let pages = Folder::new("agents-pages");
    console(&pages.0);
    let work = Folder::new("agents-work");
    let hook = |agent: &str, event: &str, more: Value| hooked(&work.0, agent, event, more);
    let call = |agent: &str, tool: &str, input: Value, save: Value| {
        called(&work.0, agent, tool, input, save)
    };
    let nothing = || json!({});
    let agents = json!([
        { "cli_kind": "claude_code" }, { "cli_kind": "opencode" }, { "cli_kind": "claude_desktop" },
        { "cli_kind": "gemini_cli" },
    ]);
    let places = json!({ "clau": "/0/id", "desk": "/1/id", "gemi": "/2/id", "open": "/3/id" });
    let machine = json!({ "hostname": "mac-uno", "os": "darwin", "daemon_version": "1.0.3" });
    let given = json!({ "daemon": "/token", "machine": "/machine/id" });
    let channel = "{{channel}}";
    let mut asked = vec![
        json!(["POST /api/machines/enroll", machine, { "as": "owner", "save": given }]),
        json!(["POST /api/machines/{{machine}}/agents", { "agents": agents }, { "as": "daemon", "save": places }]),
        hook("clau", "Probe", nothing()),
        hook("clau", "Probe", json!({ "as": "owner" })),
        hook("clau", "Probe", json!({ "agent_id": "nobody" })),
        hook("clau", "Other", nothing()),
        hook("clau", "Probe", json!({ "cwd": "" })),
        hook(
            "clau",
            "Probe",
            json!({ "orca_workspace_id": "FOLDER:00000000-0000-4000-8000-000000000001" }),
        ),
        hook("clau", "Probe", json!({ "orca_workspace_id": "folder" })),
        hook("clau", "Probe", json!({ "source": "Mal" })),
        hook("clau", "Probe", json!({ "more": 1 })),
        json!(["POST /api/memory/chat/native", 20_000, { "as": "daemon" }]),
        json!(["POST /api/memory/chat/native", null, { "as": "daemon" }]),
        json!(["POST /api/memory/chat/native", null]),
    ];
    for (agent, transports) in [
        ("clau", ["acp_prompt", "tui_prompt"]),
        ("open", ["acp_prompt", "opencode_prompt"]),
        ("desk", ["tui_prompt", "codex_appserver"]),
        ("gemi", ["antigravity_stream", "acp_prompt"]),
    ] {
        for transport in transports {
            asked.push(hook(agent, "Heartbeat", json!({ "transport": transport })));
        }
        asked.push(hook(agent, "SessionStart", json!({ "source": "startup" })));
        let name = json!({ "nickname": format!("Nick {agent}") });
        asked.push(call(agent, "chat_set_nick", name, nothing()));
        let told = json!({ "save": { (format!("{agent}_id")): "/session/id" } });
        asked.push(hook(agent, "Stop", told));
    }
    asked.extend([
        call("clau", "chat_create_channel", json!({ "name": "Uno", "task_key": "uno" }), nothing()),
        json!(["POST /api/memory/call", { "operation": "chat_channels", "input": {} }, { "as": "owner", "save": { "channel": "/items/0/id" } }]),
        call("clau", "chat_channels", json!({}), nothing()),
        call("clau", "chat_agents", json!({}), nothing()),
        call("clau", "chat_send", json!({ "text": "Hola", "title": "Un hilo", "request_id": "r1", "mentions": ["{{open_id}}"] }), nothing()),
        call("clau", "chat_send", json!({ "channel_id": channel, "text": "Hola", "title": "Un hilo", "request_id": "r1", "mentions": [] }), nothing()),
        call("open", "chat_inbox", json!({ "unread_only": true }), nothing()),
        call("open", "chat_nothing", json!({}), nothing()),
        // Only a team brings others to a channel.
        json!(["SQL UPDATE chat_sessions SET channel_id='{{channel}}' WHERE nickname IN ('Nick open','Nick desk')", null]),
        call("clau", "chat_agents", json!({}), nothing()),
        call("clau", "chat_send", json!({ "channel_id": channel, "text": "Hola", "title": "Un hilo", "request_id": "r2", "mentions": ["{{open_id}}"], "response_required": true }), nothing()),
        json!(["POST /api/memory/call", { "operation": "chat_threads", "input": { "channel_id": channel } }, { "as": "owner", "save": { "thread": "/items/0/id" } }]),
        hook("open", "UserPromptSubmit", json!({ "turn_id": "t2" })),
        hook("open", "PostToolUse", json!({ "turn_id": "t2" })),
        hook("open", "Stop", json!({ "turn_id": "t2" })),
        call("open", "chat_inbox", json!({ "unread_only": true }), nothing()),
        call("open", "chat_send", json!({ "thread_id": "{{thread}}", "text": "Listo", "request_id": "r3", "mentions": ["{{clau_id}}"] }), nothing()),
        hook("clau", "Watch", json!({ "watch_started": "2026-12-01T10:00:00.000Z", "turn_id": "t1" })),
        call("clau", "chat_inbox", json!({}), nothing()),
        call("clau", "chat_inbox", json!({ "unread_only": true }), nothing()),
    ]);
    // Who waits for something to be told is let go.
    for what in ["PUT /api/modules/agents", "PUT /api/collaboration"] {
        let waits = hook("clau", "Watch", nothing());
        let off = person(what, json!({ "enabled": false }));
        asked.push(json!(["MEANWHILE", [waits, off]]));
        asked.push(person(what, json!({ "enabled": true })));
    }
    for path in ["kick", "coordinator", "channels/delete", "channels/restore"] {
        let what = format!("POST /api/memory/chat/{path}");
        let unknown = "00000000-0000-4000-8000-000000000009";
        for body in [
            json!({}),
            json!({ "channel_id": unknown }),
            json!({ "channel_id": unknown, "reason": "Sobra" }),
            json!({ "channel_id": unknown, "reason": "Sobra", "participant_id": "{{open_id}}" }),
            json!({ "channel_id": unknown, "participant_id": "{{open_id}}", "expected_leader_id": null }),
        ] {
            asked.push(person(&what, body));
        }
        asked.push(json!([what, {}]));
        asked.push(json!([what, 5000, { "as": "owner" }]));
    }
    asked.extend([
        person("POST /api/memory/chat/coordinator", json!({ "channel_id": channel, "participant_id": "{{open_id}}", "expected_leader_id": "{{desk_id}}" })),
        person("POST /api/memory/chat/coordinator", json!({ "channel_id": channel, "participant_id": "{{open_id}}", "expected_leader_id": "{{clau_id}}" })),
        person("POST /api/memory/chat/kick", json!({ "channel_id": channel, "participant_id": "{{desk_id}}", "reason": "Sobra" })),
        person("POST /api/memory/chat/kick", json!({ "channel_id": channel, "participant_id": "{{open_id}}", "reason": "Sobra", "project_id": channel })),
        call("desk", "chat_inbox", json!({}), nothing()),
        person("POST /api/memory/chat/channels/delete", json!({ "channel_id": channel, "reason": "Sobra" })),
        person("POST /api/memory/chat/channels/restore", json!({ "channel_id": channel })),
    ]);
    for (path, filters) in [
        (
            "read-requests",
            [
                "",
                "?state=granted&limit=3&offset=2",
                "?state=other",
                "?limit=0",
            ],
        ),
        (
            "read-grants",
            ["", "?active=false", "?active=yes", "?limit=101"],
        ),
        (
            "authority-events",
            [
                "",
                "?kind=kick&limit=1",
                "?kind=kick&kind=channel_deleted",
                "?kind=NO",
            ],
        ),
    ] {
        for filter in filters {
            asked.push(person(
                &format!("GET /api/memory/chat/{path}{filter}"),
                Value::Null,
            ));
        }
        asked.push(person(
            &format!("GET /api/memory/chat/{path}?more=1"),
            Value::Null,
        ));
        asked.push(person(
            &format!("GET /api/memory/chat/{path}?project_id=1"),
            Value::Null,
        ));
        asked.push(json!([format!("GET /api/memory/chat/{path}"), null]));
    }
    let still = |asked: &mut Vec<Value>| {
        asked.extend([
            hook("clau", "Probe", nothing()),
            hook("clau", "Heartbeat", nothing()),
            call("clau", "chat_inbox", json!({}), nothing()),
            person(
                "POST /api/memory/call",
                json!({ "operation": "list_entities", "input": {} }),
            ),
            person("GET /api/memory/chat/read-grants", Value::Null),
            person(
                "POST /api/memory/chat/channels/restore",
                json!({ "channel_id": channel }),
            ),
            person(
                "POST /api/memory/call",
                json!({ "operation": "chat_agents", "input": {} }),
            ),
        ]);
    };
    for what in ["PUT /api/modules/agents", "PUT /api/collaboration"] {
        for on in [false, true] {
            asked.push(person(what, json!({ "enabled": on })));
            still(&mut asked);
        }
    }
    let asked: Vec<JsValue> = asked.iter().map(JsValue::from).collect();
    let asked = JsValue::Array(asked);
    let programs = [
        (ours as fn() -> Command, "agents-ours"),
        (theirs, "agents-theirs"),
    ];
    let seen = programs.map(|(server, name)| {
        let (asked, pages) = (asked.clone(), pages.0.clone());
        std::thread::spawn(move || answers(server(), &Folder::new(name).0, &pages, &asked))
    });
    let [ours, theirs] = seen.map(|seen| seen.join().unwrap());
    if let Ok(kept) = std::env::var("AGENTS_TRACE") {
        std::fs::write(kept, theirs.join("\n=====\n")).unwrap();
    }
    let different = compare(&asked, ours, theirs, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}

/// Without what depends on the moment or on the system: the minute, which of the targets of a
/// delivery is first, and the name of the zone, that 1.0.3 takes from ICU.
fn scheduled(answer: &str) -> String {
    let minute = Regex::new(r"(?<=(?:\d\d?/\d\d? ·|datos al) )\d\d:\d\d").unwrap();
    let deliveries = Regex::new(r#"(?<="deliveries":)\[[^\]]*\]"#).unwrap();
    let answer = answer.replace("America/Buenos_Aires", "America/Argentina/Buenos_Aires");
    let answer = minute.replace_all(&answer, "MINUTE");
    let due = Regex::new(r#"(?<="next_run_local":")[\d-]+T(?!00:30:00)[^"]*"#).unwrap();
    let answer = due.replace_all(&answer, "DUE");
    deliveries.replace_all_with(&answer, |found| {
        let mut list: Vec<Value> = serde_json::from_str(&answer[found.range()]).unwrap();
        list.sort_by_key(|it| it["target"].to_string());
        for delivery in &mut list {
            delivery["id"].take();
        }
        json!(list).to_string()
    })
}

/// What runs at its time: who creates it, its clock, its switch and what a project delegates.
#[test]
fn both_servers_run_what_is_scheduled() {
    let pages = Folder::new("schedules-pages");
    console(&pages.0);
    let work = Folder::new("schedules-work");
    let place = std::fs::canonicalize(&work.0).unwrap();
    let call = |agent: &str, tool: &str, input: Value| {
        let mut call = called(&work.0, agent, tool, input, json!({}));
        if !tool.starts_with("chat_") {
            let arguments = call[1]["params"]["arguments"].as_object_mut();
            arguments.unwrap().remove("session_key");
        }
        call
    };
    let owner = |what: &str, body: Value, more: Value| {
        let mut options = json!({ "as": "owner" });
        options
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        json!([what, body, options])
    };
    let asks = |what: &str| owner(what, Value::Null, json!({}));
    let operation = |name: &str, input: Value, more: Value| {
        owner(
            "POST /api/memory/call",
            json!({ "operation": name, "input": input }),
            more,
        )
    };
    let machine = json!({ "hostname": "mac-uno", "os": "darwin", "daemon_version": "1.0.3" });
    let given = json!({ "save": { "daemon": "/token", "machine": "/machine/id" } });
    let agents = json!([{ "cli_kind": "claude_code" }, { "cli_kind": "opencode" }]);
    let places = json!({ "clau": "/0/id", "open": "/1/id" });
    let daily = json!({ "type": "daily", "time": "00:30", "weekdays": [1, 6, 7] });
    let schedule = |template: &str, request: &str, params: Value| {
        json!({
            "project_id": "{{project}}", "template": template, "title": format!("De {request}"),
            "params": params, "recurrence": daily, "request_id": request,
        })
    };
    let reminds =
        |request: &str, message: &str| schedule("reminder", request, json!({ "message": message }));
    let run_of = |name: &str| format!("GET /api/memory/schedules/runs?schedule_id={{{{{name}}}}}");
    let due = |name: &str| {
        json!([
            format!(
                "SQL UPDATE schedules SET next_run_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 seconds') WHERE id='{{{{{name}}}}}'"
            ),
            null
        ])
    };
    let runs = json!([
        "ROWS SELECT s.template,r.trigger,r.state,r.error_code,r.skip_reason FROM schedule_runs r \
         JOIN schedules s ON s.id=r.schedule_id ORDER BY r.rowid",
        null
    ]);
    let mut asked = vec![
        owner("POST /api/machines/enroll", machine, given),
        json!(["POST /api/machines/{{machine}}/agents", { "agents": agents }, { "as": "daemon", "save": places }]),
    ];
    for agent in ["clau", "open"] {
        asked.push(hooked(
            &work.0,
            agent,
            "SessionStart",
            json!({ "source": "startup" }),
        ));
        asked.push(call(
            agent,
            "chat_set_nick",
            json!({ "nickname": format!("Nick {agent}") }),
        ));
    }
    asked.extend([
        operation(
            "create_entity",
            json!({ "kind": "project", "title": "Alfa", "data": { "folders": [place] } }),
            json!({ "save": { "project": "/id" } }),
        ),
        asks("GET /api/memory/schedules"),
        call("clau", "schedule_create", reminds("r1", "Mirar el panel")),
        call("clau", "schedule_create", reminds("r1", "Otra cosa")),
        call("open", "schedule_create", reminds("r2", "MIRAR EL PANEL")),
        call(
            "open",
            "schedule_create",
            schedule("team_health", "r3", json!({})),
        ),
        owner(
            "GET /api/memory/schedules",
            Value::Null,
            json!({ "save": { "first": "/items/0/id" } }),
        ),
        call(
            "clau",
            "schedule_get",
            json!({ "schedule_id": "{{first}}" }),
        ),
        call(
            "clau",
            "schedule_update",
            json!({ "schedule_id": "{{first}}", "expected_revision": 1, "title": "Otro título" }),
        ),
        call(
            "open",
            "schedule_pause",
            json!({ "schedule_id": "{{first}}", "expected_revision": 1 }),
        ),
        call(
            "open",
            "schedule_pause",
            json!({ "schedule_id": "{{first}}", "expected_revision": 2, "reason": "Un rato" }),
        ),
        call(
            "clau",
            "schedule_run_now",
            json!({ "schedule_id": "{{first}}", "request_id": "n0" }),
        ),
        call(
            "clau",
            "schedule_resume",
            json!({ "schedule_id": "{{first}}", "expected_revision": 3 }),
        ),
        call(
            "clau",
            "schedule_run_now",
            json!({ "schedule_id": "{{first}}", "request_id": "n1" }),
        ),
        owner(
            &run_of("first"),
            Value::Null,
            json!({ "until": "succeeded", "save": { "run": "/items/0/id" } }),
        ),
        call(
            "clau",
            "schedule_run_now",
            json!({ "schedule_id": "{{first}}", "request_id": "n1" }),
        ),
        asks("GET /api/memory/schedules/runs/{{run}}"),
        owner(
            "PUT /api/memory/schedules/runs/{{run}}/read",
            Value::Null,
            json!({}),
        ),
        owner(
            "DELETE /api/memory/schedules/runs/{{run}}/read",
            Value::Null,
            json!({}),
        ),
        owner(
            "POST /api/memory/schedules/runs/read",
            json!({ "read": true, "all": true }),
            json!({}),
        ),
        asks("GET /api/memory/schedules/feed"),
        asks("GET /api/memory/schedules/feed?after=0"),
        // The clock finds it.
        due("first"),
        owner("POST /api/memory/schedules/kick", Value::Null, json!({})),
        json!(["ROWS SELECT 1", null]),
    ]);
    asked.push(json!([
        "WAIT SELECT count(*)=2 FROM schedule_runs WHERE state='succeeded'",
        null
    ]));
    asked.push(asks(&run_of("first")));
    asked.push(runs.clone());
    for (name, template, params) in [
        (
            "synthesis",
            "custom_synthesis",
            json!({ "topic": "Lo que falta" }),
        ),
        ("status", "project_status", json!({})),
        ("brief", "daily_brief", json!({})),
        ("close", "daily_close", json!({})),
    ] {
        asked.push(call(
            "clau",
            "schedule_create",
            schedule(template, name, params),
        ));
        let named = json!({ name: "/items/0/id" });
        asked.push(owner(
            "GET /api/memory/schedules?limit=1",
            Value::Null,
            json!({ "save": named }),
        ));
        let request = json!({ "request_id": format!("n-{name}") });
        asked.push(owner(
            &format!("POST /api/memory/schedules/{{{{{name}}}}}/run_now"),
            request,
            json!({}),
        ));
        asked.push(json!([format!("WAIT SELECT count(*)=1 FROM schedule_runs WHERE schedule_id='{{{{{name}}}}}' AND finished_at IS NOT NULL"), null]));
        asked.push(asks(&run_of(name)));
        asked.push(json!([format!("ROWS SELECT kind,title,body_md FROM schedule_artifacts WHERE run_id=(SELECT id FROM schedule_runs WHERE schedule_id='{{{{{name}}}}}')"), null]));
    }
    let spec = json!({ "cli": "claude_code", "model": "modelo", "effort": "high" });
    let document = json!({
        "schema_version": 1, "roster": { "coordinator": spec, "project_agent": spec },
        "item_kinds": ["jira_worklog"], "repository_ids": [],
        "limits": { "max_concurrent_plans": 2, "max_runtime_minutes": 60 },
    });
    let automation = "/api/memory/projects/{{project}}/automation";
    let leads = json!([
        "ROWS SELECT c.name,c.path LIKE '%automation-workspaces%',c.closed_at IS NULL,s.agent_id,s.capability \
         FROM chat_channels c LEFT JOIN chat_sessions s ON s.id=c.leader_id WHERE c.scope_key LIKE 'automation:%' \
         ORDER BY c.rowid",
        null
    ]);
    asked.extend([
        asks(&format!("GET {automation}")),
        call("clau", "chat_create_channel", json!({ "name": "Uno", "task_key": "uno" })),
        // Those of the same name have no order.
        json!(["SQL UPDATE chat_channels SET name=name||rowid WHERE name<>'Uno'", null]),
        operation("chat_channels", json!({}), json!({ "save": { "channel": "/items/0/id" } })),
        owner(&format!("PUT {automation}"), json!({ "enabled": true, "expected_version": null, "channel_id": "{{channel}}", "document": document, "channel": { "name": "Automático", "objective": "Seguir" } }), json!({})),
        leads.clone(),
        asks(&format!("GET {automation}")),
        call("clau", "project_automation_status", json!({ "project_id": "{{project}}" })),
        call("clau", "push_propose", json!({ "project_id": "{{project}}", "repo_path": work.0, "branch": "x", "local_sha": "a".repeat(40), "reason": "Listo", "request_id": "p1" })),
        owner(&format!("PUT {automation}"), json!({ "enabled": false, "expected_version": 1, "channel_id": null }), json!({})),
        leads,
    ]);
    // While it is off nothing runs, and what is due waits.
    for on in [false, true] {
        asked.extend([owner(
            "PUT /api/automations",
            json!({ "automations_enabled": on }),
            json!({}),
        )]);
        // What was due runs by itself.
        if on {
            asked.push(json!(["WAIT SELECT count(*)=2 FROM schedule_runs WHERE schedule_id='{{status}}' AND finished_at IS NOT NULL", null]));
        }
        asked.extend([
            call(
                "clau",
                "schedule_create",
                reminds(&format!("again-{on}"), &format!("Otra vez {on}")),
            ),
            owner("POST /api/memory/schedules/kick", Value::Null, json!({})),
        ]);
        if !on {
            asked.push(due("status"));
        }
        asked.push(asks("GET /api/memory/schedules?limit=2"));
        asked.push(runs.clone());
    }
    asked.extend([
        json!(["SQL UPDATE schedule_runs SET state='running',finished_at=NULL WHERE schedule_id='{{status}}'", null]),
        operation("context", json!({ "project_id": "{{project}}" }), json!({ "only": "/attention" })),
        operation("delete_entity", json!({ "id": "{{project}}" }), json!({})),
        json!(["ROWS SELECT template,state,cancelled_by FROM schedules ORDER BY rowid", null]),
        runs,
        asks("GET /api/memory/schedules"),
        asks("GET /api/memory/schedule-constraints"),
    ]);
    let asked: Vec<JsValue> = asked.iter().map(JsValue::from).collect();
    let asked = JsValue::Array(asked);
    let programs = [
        (ours as fn() -> Command, "schedules-ours"),
        (theirs, "schedules-theirs"),
    ];
    let seen = programs.map(|(server, name)| {
        let (asked, pages) = (asked.clone(), pages.0.clone());
        std::thread::spawn(move || answers(server(), &Folder::new(name).0, &pages, &asked))
    });
    let [ours, theirs] = seen.map(|seen| {
        let seen = seen.join().unwrap();
        seen.iter()
            .map(|answer| scheduled(answer))
            .collect::<Vec<_>>()
    });
    if let Ok(kept) = std::env::var("SCHEDULES_TRACE") {
        let steps = items(&asked).iter().map(stringify);
        let lines = steps.zip(ours.iter().zip(&theirs));
        let lines =
            lines.map(|(step, (ours, theirs))| format!("== {step}\n{ours}\n--\n{theirs}\n"));
        std::fs::write(kept, lines.collect::<String>()).unwrap();
    }
    let different = compare(&asked, ours, theirs, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}

/// The settings of the assistants, a conversation that a program of the computer answers, their
/// work, and what is left of them when their module or another one is off.
#[cfg(unix)]
#[test]
fn both_servers_keep_the_assistants() {
    use std::os::unix::fs::PermissionsExt;

    let pages = Folder::new("assistants-pages");
    console(&pages.0);
    let asks = |what: &str| person(what, Value::Null);
    let module = |name: &str, on: bool| {
        person(
            &format!("PUT /api/modules/{name}"),
            json!({ "enabled": on }),
        )
    };
    let made = |title: &str, name: &str, data: Value| {
        let input = json!({ "kind": "project", "title": title, "data": data });
        let body = json!({ "operation": "create_entity", "input": input });
        json!(["POST /api/memory/call", body, { "as": "owner", "save": { name: "/id" } }])
    };
    let unknown = "00000000-0000-4000-8000-000000000001";
    let config = json!({ "active": true, "roles": ["secretary", "pm"], "repository": "" });
    let profile = |project: &str, version: u32, config: &Value| {
        let body = json!({ "version": version, "config": config });
        person(&format!("PUT /api/assistants/projects/{project}"), body)
    };
    let says = |text: &str, more: Value| {
        let mut body = json!({ "text": text });
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        body
    };
    let everything = || {
        [
            asks("GET /api/assistants/settings"),
            asks("GET /api/assistants/projects"),
            asks("GET /api/assistants/projects/{{faro}}"),
            asks("GET /api/assistants/projects/{{faro}}/chat"),
            asks("GET /api/assistants/chat"),
            asks("GET /api/assistants/inbox?state=attention"),
            asks("GET /api/assistants/inbox?project={{faro}}&limit=5&q=nada"),
            asks("GET /api/assistants/work"),
            asks("GET /api/assistants/work/{{faro}}"),
            asks("GET /api/assistants/notices"),
        ]
    };
    let mut asked = vec![json!(["GET /api/assistants/settings", null, {}])];
    asked.extend(everything().into_iter().take(2));
    asked.extend([
        made("Faro", "faro", json!({ "aliases": ["El faro"] })),
        made("Libre", "free", json!({})),
        profile("{{faro}}", 0, &config),
        profile("{{faro}}", 0, &config),
        profile("{{free}}", 0, &json!({ "active": true, "roles": [] })),
        profile(unknown, 0, &config),
        asks(&format!("GET /api/assistants/projects/{unknown}")),
        asks("GET /api/assistants/projects/otro"),
        person("PUT /api/assistants/settings", json!({ "version": 0, "config": { "timezone": "America/Argentina/Buenos_Aires", "style": "Breve" } })),
        person("PUT /api/assistants/settings", json!({ "version": 9, "config": {} })),
    ]);
    // The first review comes at a moment of each one.
    let reviewed = json!([
        "WAIT SELECT count(*)>0 AND count(*)=count(last_scan) FROM assistant_profiles",
        null
    ]);
    asked.push(reviewed.clone());
    asked.extend(everything());
    let chat = "POST /api/assistants/projects/{{faro}}/chat";
    asked.extend([
        // Nobody chose who answers.
        person(chat, says("¿Qué hay?", json!({}))),
        json!(["SQL INSERT INTO settings(key,value) VALUES('ai','{\"extraction\":\"claude_code\",\"extraction_model\":\"m1\",\"remote_processing_enabled\":true}') ON CONFLICT(key) DO UPDATE SET value=excluded.value", null]),
        person(chat, says("¿Qué hay?", json!({ "request_id": unknown }))),
        person(chat, says("¿Qué hay?", json!({ "request_id": unknown }))),
        person(chat, says("", json!({}))),
        person("POST /api/assistants/chat", says("¿Cómo viene todo?", json!({}))),
        person("POST /api/assistants/work/{{faro}}", json!({ "role": "pm", "objective": "Ordenar", "request_id": unknown })),
        person("POST /api/assistants/work/{{faro}}", json!({ "role": "nadie", "objective": "Ordenar", "request_id": unknown })),
        json!(["WAIT SELECT count(*)>0 AND count(*)=sum(state IN ('done','failed','blocked')) FROM assistant_work", null]),
        person(&format!("POST /api/assistants/work/{{{{faro}}}}/{unknown}/retry"), json!({})),
        person("POST /api/assistants/cases/dismiss", json!({ "ids": [unknown] })),
        person("POST /api/assistants/cases/restore", json!({ "ids": [] })),
        asks(&format!("GET /api/assistants/cases/{unknown}")),
        person(&format!("POST /api/assistants/slack/{unknown}/approve"), json!({ "revision": 1 })),
        person("POST /api/assistants/notices/claim", json!({ "consumer": unknown })),
        asks(&format!("GET /api/assistants/notices/{unknown}")),
        person(&format!("POST /api/assistants/notices/{unknown}/seen"), json!({ "revision": 1 })),
        person("POST /api/assistants/projects/{{faro}}/shadow", json!({})),
        person("POST /api/assistants/automations/{{faro}}/close/compare", json!({})),
        person("POST /api/assistants/scan", json!({})),
        person("POST /api/assistants/projects/{{faro}}/scan", json!({})),
    ]);
    asked.extend(everything());
    let kept = json!([
        "ROWS SELECT role,state,objective,attempts,result FROM assistant_work ORDER BY rowid",
        null
    ]);
    asked.push(kept.clone());
    let unseen = json!([
        "SQL UPDATE assistant_profiles SET last_scan=NULL,last_error=NULL",
        null
    ]);
    // A change of a module cuts the review in course, and which one that is depends on the moment.
    for name in ["assistants", "memory", "connections", "agents", "mcp"] {
        asked.extend([unseen.clone(), module(name, false)]);
        if !["assistants", "memory"].contains(&name) {
            asked.push(reviewed.clone());
        }
        asked.extend(everything());
        asked.push(person(chat, says("¿Y ahora?", json!({}))));
        asked.extend([unseen.clone(), module(name, true), reviewed.clone()]);
        asked.push(asks("GET /api/assistants/projects"));
    }
    asked.extend([
        person(chat, says("Delegá esto", json!({}))),
        json!([
            "ROWS SELECT role,objective,scope FROM assistant_work ORDER BY rowid",
            null
        ]),
        person(
            "POST /api/memory/call",
            json!({ "operation": "delete_entity", "input": { "id": "{{faro}}" } }),
        ),
    ]);
    asked.extend(everything());
    asked.push(kept);
    let is_chosen = |step: &Value| step[0].as_str().unwrap().starts_with("SQL INSERT");
    let chosen = asked.iter().position(is_chosen).unwrap();
    let asked: Vec<JsValue> = asked.iter().map(JsValue::from).collect();
    let asked = JsValue::Array(asked);
    let run = |server: Command, name: &str| {
        let folder = Folder::new(name);
        let claude = folder.0.join("tmp/claude");
        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        let answered = |output: Value| {
            json!({
                "type": "result", "subtype": "success", "session_id": "s1",
                "usage": { "input_tokens": 3, "output_tokens": 6 }, "structured_output": output,
            })
        };
        let plain = answered(json!({ "reply": "Todo en orden" }));
        let task = json!({ "role": "secretary", "objective": "Seguir con esto" });
        let handed = answered(json!({ "reply": "Lo delego", "delegate": task }));
        let worked = answered(json!({
            "summary": "Ordenado", "criteria": ["Uno"], "missing": [], "citations": [], "delegate": [],
        }));
        let script = format!(
            "#!/bin/sh\necho turn >> \"$HOME/told\"\nasked=$(/bin/cat)\ncase \"$*\" in\n\
             *'\"summary\"'*) echo '{worked}'; exit ;;\nesac\ncase \"$asked\" in\n\
             *Delegá*) echo '{handed}' ;;\n*) echo '{plain}' ;;\nesac\n"
        );
        std::fs::write(&claude, script).unwrap();
        std::fs::set_permissions(&claude, PermissionsExt::from_mode(0o755)).unwrap();
        let moments = r#"(?<="lease_pid":)\d+|(?<="snapshot":")\w{64}|(?<=\d\d/\d\d · )\d\d:\d\d"#;
        let moments = Regex::new(moments).unwrap();
        let seen = answers(server, &folder.0, &pages.0, &asked);
        let seen = seen
            .iter()
            .map(|answer| moments.replace_all(answer, "MOMENT"));
        let mut seen: Vec<String> = seen.collect();
        // Until there is a model, the projects without one are counted as their cycles go by.
        let without =
            Regex::new(r#""model":\{"gap":(null,"projects":0|"disabled","projects":[12])\}"#);
        let without = without.unwrap();
        for answer in &mut seen[..chosen] {
            *answer = without.replace_all(answer, "\"model\":\"MOMENT\"");
        }
        let told = std::fs::read_to_string(folder.0.join("told")).unwrap_or_default();
        seen.push(format!("{} turns", told.lines().count()));
        seen
    };
    let (ours, theirs) = std::thread::scope(|scope| {
        let theirs = scope.spawn(|| run(theirs(), "assistants-theirs"));
        (run(ours(), "assistants-ours"), theirs.join().unwrap())
    });
    if let Ok(kept) = std::env::var("ASSISTANTS_TRACE") {
        let steps = items(&asked).iter().map(stringify);
        let steps = steps.chain(["turns".to_owned()]);
        let lines = steps.zip(ours.iter().zip(&theirs));
        let lines =
            lines.map(|(step, (ours, theirs))| format!("== {step}\n{ours}\n--\n{theirs}\n"));
        std::fs::write(kept, lines.collect::<String>()).unwrap();
    }
    assert_eq!(ours.last(), theirs.last());
    let different = compare(&asked, ours, theirs, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}

/// The answer with the keys of its body in order.
fn in_order(answer: &str) -> String {
    fn ordered(value: Value) -> Value {
        match value {
            Value::Object(fields) => {
                let fields = fields.into_iter().map(|(key, value)| (key, ordered(value)));
                let sorted: std::collections::BTreeMap<_, _> = fields.collect();
                Value::Object(sorted.into_iter().collect())
            }
            Value::Array(items) => Value::Array(items.into_iter().map(ordered).collect()),
            other => other,
        }
    }
    let (head, body) = answer.split_once("\n{").unwrap();
    let body = serde_json::from_str(&format!("{{{body}")).unwrap();
    format!("{head}\n{}", ordered(body))
}

/// What tells each module apart: entries of its routes, its operations and its tools.
fn every_module() -> Vec<Value> {
    let asks = |what: &str| person(what, Value::Null);
    let operation = |name: &str, input: Value| {
        let body = json!({ "operation": name, "input": input });
        person("POST /api/memory/call", body)
    };
    let tools = json!([
        "POST /api/memory/mcp",
        { "jsonrpc": "2.0", "id": 1, "method": "tools/list" },
        { "headers": { "Authorization": "{{memory}}", "Accept": "application/json, text/event-stream" } },
    ]);
    vec![
        asks("GET /api/modules"),
        asks("GET /api/memory/status"),
        // connections
        asks("GET /api/memory/jira-settings"),
        operation("list_connectors", json!({})),
        // agents
        asks("GET /api/memory/teams/preferences"),
        asks("GET /api/memory/chat/read-requests"),
        asks("GET /api/machines"),
        // memory
        operation("list_entities", json!({ "kind": "project" })),
        operation("list_rules", json!({})),
        // mcp
        asks("GET /api/catalog/servers"),
        asks("GET /api/oauth/settings"),
        tools,
        // skills
        asks("GET /api/catalog/skills"),
        operation(
            "skill_reference",
            json!({ "section": "local-collaboration" }),
        ),
        // transcriptions
        asks("GET /api/memory/media"),
        asks("GET /api/memory/recordings"),
        asks("GET /api/memory/recordings/settings"),
        asks("GET /api/memory/recordings/upcoming"),
        // schedules
        asks("GET /api/memory/schedules"),
        asks("GET /api/memory/schedules/feed"),
        asks("GET /api/memory/schedule-constraints"),
        asks("GET /api/memory/projects/{{faro}}/automation"),
        operation("schedule_list", json!({})),
        // sharing
        asks("GET /api/memory/interhub/orphans"),
        person(
            "POST /api/memory/sharing/call",
            json!({ "operation": "recovery_phrase", "project_id": "{{faro}}" }),
        ),
        // assistants
        asks("GET /api/assistants/settings"),
        asks("GET /api/assistants/projects"),
        asks("GET /api/assistants/notices"),
    ]
}

/// Each module off, on and off again while the hub runs, and then the hub starts with it off; last,
/// all of them off at once.
#[test]
fn both_servers_switch_every_module() {
    const MODULES: [&str; 9] = [
        "connections",
        "agents",
        "memory",
        "mcp",
        "skills",
        "transcriptions",
        "schedules",
        "sharing",
        "assistants",
    ];
    let pages = Folder::new("modules-pages");
    console(&pages.0);
    let switch = |name: &str, on: bool| {
        person(
            &format!("PUT /api/modules/{name}"),
            json!({ "enabled": on }),
        )
    };
    let project =
        json!({ "operation": "create_entity", "input": { "kind": "project", "title": "Faro" } });
    let mut first = vec![json!([
        "POST /api/memory/call",
        project,
        { "as": "owner", "save": { "faro": "/id" } },
    ])];
    // The first review of the project would come at a moment of each one.
    first.push(person(
        "POST /api/assistants/projects/{{faro}}/scan",
        json!({}),
    ));
    first.push(json!([
        "WAIT SELECT count(*)>0 AND count(*)=count(last_scan) FROM assistant_profiles",
        null
    ]));
    first.extend(every_module());
    // One process for each: what the previous one leaves off is how the next one starts.
    let mut lives = Vec::new();
    let mut life = first;
    for name in MODULES {
        life.push(switch(name, false));
        life.extend(every_module());
        life.push(switch(name, true));
        life.extend(every_module());
        life.push(switch(name, false));
        lives.push(life);
        life = every_module();
        life.push(switch(name, true));
        life.extend(every_module());
    }
    life.extend(MODULES.map(|name| switch(name, false)));
    life.extend(every_module());
    lives.push(life);
    let mut life = every_module();
    life.extend(MODULES.map(|name| switch(name, true)));
    life.extend(every_module());
    lives.push(life);
    let asked: Vec<JsValue> = lives.iter().flatten().map(JsValue::from).collect();
    let asked = JsValue::Array(asked);
    let sizes: Vec<usize> = lives.iter().map(Vec::len).collect();
    let run = |server: fn() -> Command, name: &str| {
        let folder = Folder::new(name);
        let mut steps = items(&asked).iter();
        let (mut seen, mut project) = (Vec::new(), None);
        for size in &sizes {
            let port = free_port();
            let program = Program::start(server(), &folder.0, &pages.0, port);
            let mut side = Side::new(port, &folder.0);
            side.enter();
            side.saved.extend(project.take());
            seen.extend(steps.by_ref().take(*size).map(|step| {
                let answer = side.ask(step);
                // The status is built in another order, which nobody reads.
                match string(Some(item(step, 0))).as_deref() {
                    Some("GET /api/memory/status") => in_order(&answer),
                    _ => answer,
                }
            }));
            project = side.saved.remove_entry("faro");
            program.leave();
        }
        seen
    };
    let (ours, theirs) = std::thread::scope(|scope| {
        let theirs = scope.spawn(|| run(theirs, "modules-theirs"));
        (run(ours, "modules-ours"), theirs.join().unwrap())
    });
    if let Ok(kept) = std::env::var("MODULES_TRACE") {
        let steps = items(&asked).iter().map(stringify);
        let lines = steps.zip(ours.iter().zip(&theirs));
        let lines =
            lines.map(|(step, (ours, theirs))| format!("== {step}\n{ours}\n--\n{theirs}\n"));
        std::fs::write(kept, lines.collect::<String>()).unwrap();
    }
    for name in MODULES {
        let refused = format!("\"module\":\"{name}\"");
        let is_refused = |answer: &String| answer.starts_with("409") && answer.contains(&refused);
        assert!(ours.iter().any(is_refused), "nothing of {name} is refused");
    }
    let different = compare(&asked, ours, theirs, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}

/// What the tests of the turns of an assistant have in common.
fn node_says(script: &str) -> String {
    let asked = Command::new("node").args(["-p", script]).output().unwrap();
    String::from_utf8(asked.stdout).unwrap().trim().to_owned()
}

/// Puts `turn-cli.mjs` where the hub looks for Claude Code: a script of its own, and on Windows the
/// one of its npm package.
fn stand_in_claude(temporary: &Path) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let script = std::fs::read_to_string(fixtures.join("turn-cli.mjs")).unwrap();
    let node = node_says("process.execPath");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let claude = temporary.join("claude");
        std::fs::write(&claude, format!("#!{node}\n{script}")).unwrap();
        std::fs::set_permissions(&claude, PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(temporary.join("package.json"), r#"{"type":"module"}"#).unwrap();
        for program in ["codex", "kiro-cli"] {
            stand_in(&temporary.join(program));
        }
    }
    #[cfg(windows)]
    {
        let _ = node;
        let package = temporary.join("node_modules/@anthropic-ai/claude-code");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("cli.js"), script).unwrap();
        std::fs::write(package.join("package.json"), r#"{"type":"module"}"#).unwrap();
    }
}

/// The program, which on Windows finds `node` after the stand-ins to run their scripts.
fn with_node(command: &mut Command, temporary: &Path) {
    if !cfg!(windows) {
        return;
    }
    let node = PathBuf::from(node_says("process.execPath"));
    let root = std::env::var_os("SystemRoot").unwrap_or_default();
    let shell = Path::new(&root).join("System32/WindowsPowerShell/v1.0");
    let folders = [temporary, node.parent().unwrap(), &shell];
    command.env("PATH", std::env::join_paths(folders).unwrap());
}

/// A turn of an assistant that reaches its teams and reads the catalog through the hub, and the
/// contracts it verifies in a server of Notion.
#[test]
fn both_servers_give_a_turn_its_teams_and_contracts() {
    let pages = Folder::new("turns-pages");
    console(&pages.0);
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let computer = node_says("require('node:os').hostname()");
    let node = node_says("process.execPath");
    let module = |name: &str, on: bool| {
        person(
            &format!("PUT /api/modules/{name}"),
            json!({ "enabled": on }),
        )
    };
    let says = || {
        person(
            "POST /api/assistants/projects/{{faro}}/chat",
            json!({ "text": "PRUEBA" }),
        )
    };
    // The key of the last turn, once it ended.
    let again = || {
        let body = json!({ "operation": "list" });
        json!(["POST /api/assistants/teams/call", body, { "as": "turn" }])
    };
    let server = |slug: &str, address: &str| {
        let body =
            json!({ "slug": slug, "display_name": slug, "transport": "http", "url": address });
        json!(["POST /api/catalog/servers", body, { "as": "owner", "save": { slug: "/id" } }])
    };
    let probe = |slug: &str| {
        person(
            &format!("POST /api/catalog/servers/{{{{{slug}}}}}/probe"),
            Value::Null,
        )
    };
    let made = json!({ "kind": "project", "title": "Faro", "data": {} });
    let profile = json!({ "active": true, "roles": ["secretary"], "repository": "" });
    let notion = json!({ "database": "collection://aaaaaaaa-1111-4111-8111-111111111111", "areas": ["DevOps"] });
    let settings = json!({ "notion_contracts": notion });
    let contracts = "SELECT data->'$.notion_contracts' FROM entities WHERE kind='project'";
    let mut asked = vec![
        json!(["POST /api/memory/call", { "operation": "create_entity", "input": made }, { "as": "owner", "save": { "faro": "/id" } }]),
        person(
            "PUT /api/assistants/projects/{{faro}}",
            json!({ "version": 0, "config": profile }),
        ),
        person(
            "PUT /api/assistants/settings",
            json!({ "version": 0, "config": settings }),
        ),
        // The one of the starter catalog, moved to the synthetic server before it is used.
        json!(["NOTION", null]),
        person(
            "PATCH /api/catalog/servers/{{notion}}",
            json!({ "url": "{{notion_server}}", "auth": "none" }),
        ),
        probe("notion"),
        person("POST /api/assistants/scan", json!({})),
        json!([
            "WAIT SELECT count(*) FROM entities WHERE data->>'$.notion_contracts.status'='verified'",
            null
        ]),
        json!([format!("ROWS {contracts}"), null]),
        json!([
            "SQL INSERT INTO settings(key,value) VALUES('ai','{\"extraction\":\"claude_code\",\"extraction_model\":\"m1\",\"remote_processing_enabled\":true}') ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            null
        ]),
        json!(["POST /api/machines/enroll", { "hostname": computer, "os": "darwin", "daemon_version": "1.0.3" }, { "as": "owner", "save": { "daemon": "/token", "machine": "/machine/id" } }]),
        json!(["POST /api/machines/{{machine}}/agents", { "agents": [{ "cli_kind": "claude_code", "cli_version": "2.1", "config_path": "/h/.claude.json" }] }, { "as": "daemon" }]),
        // Another server of this computer is no source of read tools.
        server("other", "{{notion_server}}"),
        probe("other"),
        says(),
        json!(["KEY", null]),
        again(),
        says(),
        json!(["KEY", null]),
    ];
    for name in ["assistants", "agents", "mcp", "memory"] {
        asked.extend([module(name, false), again(), says(), module(name, true)]);
        asked.extend([says(), json!(["KEY", null]), again()]);
    }
    let asked: Vec<JsValue> = asked.iter().map(JsValue::from).collect();
    let run = |server: Command, name: &str| {
        let folder = Folder::new(name);
        let temporary = folder.0.join("tmp");
        std::fs::create_dir_all(&temporary).unwrap();
        stand_in_claude(&temporary);
        let record = folder.0.join("notion-calls");
        let mut notion = Command::new(&node);
        notion.arg(fixtures.join("notion.mjs")).arg(&record);
        let mut notion = Atlassian(notion.stdout(Stdio::piped()).spawn().unwrap());
        let mut listening = String::new();
        let output = notion.0.stdout.take().unwrap();
        BufReader::new(output).read_line(&mut listening).unwrap();
        let listening = format!("127.0.0.1:{}", listening.trim());

        let port = free_port();
        let mut command = Program::command(server, &folder.0, &pages.0, port);
        command.env(
            "AGENTHUB_OAUTH_REDIRECT_URL",
            format!("http://127.0.0.1:{port}/oauth/callback"),
        );
        with_node(&mut command, &temporary);
        let program = Program::attending(command, port);
        let mut side = Side::new(port, &folder.0);
        side.enter();
        let address = format!("http://{listening}/mcp");
        side.saved.insert("notion_server".to_owned(), address);
        side.saved.insert("turn".to_owned(), "none".to_owned());
        side.person.push((listening, "NOTION"));
        let mut seen: Vec<String> = Vec::new();
        for step in &asked {
            if string(Some(item(step, 0))).as_deref() == Some("NOTION") {
                let list = r#"["GET /api/catalog/servers",null,{"as":"owner"}]"#;
                let list = side.ask(&parse(list).unwrap());
                let list = parse(list.rsplit_once('\n').unwrap().1).unwrap();
                let is_notion =
                    |server: &&JsValue| string(server.get("slug")).as_deref() == Some("notion");
                let notion = items(&list).iter().find(is_notion).unwrap();
                let id = string(notion.get("id")).unwrap();
                side.saved.insert("notion".to_owned(), id);
                seen.push("NOTION".to_owned());
            } else if string(Some(item(step, 0))).as_deref() == Some("KEY") {
                let kept = std::fs::read_to_string(folder.0.join("kept.json"));
                let kept = parse(&kept.unwrap()).unwrap();
                let token = string(kept.get("token")).unwrap();
                side.saved.insert("turn".to_owned(), token);
                seen.push("KEY".to_owned());
            } else {
                seen.push(side.ask(step));
            }
        }
        program.leave();
        let told = std::fs::read_to_string(folder.0.join("told")).unwrap();
        let calls = std::fs::read_to_string(&record).unwrap();
        (seen, told, calls)
    };
    let (ours, theirs) = std::thread::scope(|scope| {
        let theirs = scope.spawn(|| run(theirs(), "turns-theirs"));
        (run(ours(), "turns-ours"), theirs.join().unwrap())
    });
    if let Ok(kept) = std::env::var("TURNS_TRACE") {
        let steps = asked.iter().map(stringify);
        let lines = steps.zip(ours.0.iter().zip(&theirs.0));
        let lines =
            lines.map(|(step, (ours, theirs))| format!("== {step}\n{ours}\n--\n{theirs}\n"));
        let mut trace: String = lines.collect();
        trace.push_str(&format!("== told\n{}--\n{}", ours.1, theirs.1));
        trace.push_str(&format!("== calls\n{}--\n{}", ours.2, theirs.2));
        std::fs::write(kept, trace).unwrap();
    }
    let turns: Vec<String> = theirs.1.lines().map(str::to_owned).collect();
    let formed = turns
        .iter()
        .filter(|turn| turn.contains("\"tools\":[{"))
        .count();
    assert!(formed > 2, "{turns:?}");
    assert!(
        turns.iter().any(|turn| turn.contains("mcp__hub__")),
        "{turns:?}"
    );
    assert!(
        theirs.2.contains("notion-query-data-sources"),
        "{}",
        theirs.2
    );
    let lines = |text: &str| text.lines().map(str::to_owned).collect::<Vec<_>>();
    assert_eq!(plain(lines(&ours.1), false), plain(lines(&theirs.1), false));
    // The clock asks again every 45 seconds, once more on the slower side.
    let calls = |text: &str| lines(text).into_iter().collect::<BTreeSet<_>>();
    assert_eq!(calls(&ours.2), calls(&theirs.2));
    let asked = JsValue::Array(asked);
    let different = compare(&asked, ours.0, theirs.0, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}

/// What each stand-in answers when it is asked for its models.
#[cfg(unix)]
fn known_programs() -> Value {
    let claude = json!([{ "value": "opus", "displayName": "Opus", "supportedEffortLevels": ["low", "high"] }]);
    let listed = json!({ "type": "control_response", "response": { "request_id": "models", "subtype": "success", "response": { "models": claude } } });
    let codex = json!([{ "model": "gpt", "displayName": "GPT", "isDefault": true, "supportedReasoningEfforts": [{ "reasoningEffort": "low" }] }]);
    let kiro = json!([{ "id": "model", "currentValue": "auto", "options": [{ "value": "auto", "name": "Auto" }] }]);
    let answered =
        |id: u8, result: Value| json!([{ "jsonrpc": "2.0", "id": id, "result": result }]);
    json!({
        "claude": [{ "when": "--input-format", "talk": [["initialize", [listed]]] }],
        "codex": [{ "when": "app-server", "talk": [
            ["\"initialize\"", [{ "id": 0, "result": {} }]],
            ["model/list", [{ "id": 1, "result": { "data": codex, "nextCursor": null } }]],
        ] }],
        "kiro-cli": [
            { "when": "acp", "talk": [
                ["\"initialize\"", answered(0, json!({ "protocolVersion": 1 }))],
                ["session/new", answered(1, json!({ "sessionId": "sess_1", "configOptions": kiro }))],
            ] },
            { "when": "--list-models", "out": [{ "models": [{ "model_id": "auto", "model_name": "Auto" }] }] },
        ],
    })
}

/// The program without the ones of the person: macOS refuses to start anything of Homebrew, of
/// `/usr/local` or the keychain, but `node`. 1.0.3 looks at processes with `ps`, which has another
/// owner and so only starts outside a sandbox. Elsewhere the stand-ins come first in the `PATH`.
#[cfg(unix)]
fn confined(server: Command) -> Command {
    if !cfg!(target_os = "macos") {
        return server;
    }
    let node = std::fs::canonicalize(node_says("process.execPath")).unwrap();
    let profile = format!(
        "(version 1)(allow default)(deny process-exec* (subpath \"/opt/homebrew\") (subpath \
         \"/usr/local\") (literal \"/usr/bin/security\"))(allow process-exec* (literal \"{}\"))\
         (allow process-exec (literal \"/bin/ps\") (with no-sandbox))",
        node.display()
    );
    let mut confined = Command::new("/usr/bin/sandbox-exec");
    let program = match server.get_program() == std::ffi::OsStr::new(&node_says("process.execPath"))
    {
        true => node.into_os_string(),
        false => server.get_program().to_owned(),
    };
    confined.arg("-p").arg(profile).arg(program);
    confined.args(server.get_args());
    confined
}

/// A turn that asks the catalog, plans a team over a repository, launches it and closes it, with
/// stand-ins of the programs of the agents.
#[cfg(unix)]
#[test]
fn both_servers_form_a_team_from_a_turn() {
    let pages = Folder::new("team-pages");
    console(&pages.0);
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let worker = fixtures.join("worker.mjs");
    let run = |server: Command, name: &str| {
        let folder = Folder::new(name);
        let folder_path = std::fs::canonicalize(&folder.0).unwrap();
        let temporary = folder_path.join("tmp");
        let fake = folder_path.join("fake");
        let repository = folder_path.join("repository");
        for made in [&temporary, &fake, &repository] {
            std::fs::create_dir_all(made).unwrap();
        }
        stand_in_claude(&temporary);
        // Asked for its models, each program is `engine.mjs`; for what a member needs, `worker.mjs`.
        let node = node_says("process.execPath");
        let engine = fixtures.join("engine.mjs");
        for program in ["codex", "kiro-cli"] {
            let script = format!(
                "#!/bin/sh\ncase \"$*\" in\n*--version*|*--help*|*generate-json-schema*|*auth*) exec \
                 '{node}' '{worker}' {program} \"$@\" ;;\nesac\ncase \"$PWD\" in\n*/fleet-workspaces/*) exec \
                 '{node}' '{worker}' {program} \"$@\" ;;\nesac\nexec '{node}' '{}' {program} \"$@\"\n",
                engine.display(),
                worker = worker.display(),
            );
            std::fs::write(temporary.join(program), script).unwrap();
        }
        let script = serde_json::to_vec(&known_programs()).unwrap();
        std::fs::write(fake.join("script.json"), script).unwrap();
        let git = |asked: &[&str]| {
            let mut git = Command::new("git");
            git.arg("-C").arg(&repository).env("GIT_CONFIG_GLOBAL", "");
            git.args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]);
            let done = git.args(asked).output().unwrap();
            assert!(done.status.success(), "{done:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "uno"]);

        let port = free_port();
        let mut command = Program::command(confined(server), &folder_path, &pages.0, port);
        let path = format!("{}:/usr/bin:/bin", temporary.display());
        command
            .env("PATH", path)
            .env("FAKE_DIR", &fake)
            .env("FAKE_WORKER", &worker)
            .env("FAKE_ENGINE", &engine)
            .env("STAND_IN", &fake)
            .env(
                "AGENTHUB_OAUTH_REDIRECT_URL",
                format!("http://127.0.0.1:{port}/oauth/callback"),
            );
        let program = Program::attending(command, port);
        let mut side = Side::new(port, &folder_path);
        side.enter();
        let made = json!({ "kind": "project", "title": "Faro", "data": {} });
        let profile = json!({ "active": true, "repository": repository });
        let other = json!({ "kind": "project", "title": "Otro", "data": {} });
        let asked = [
            json!(["POST /api/memory/call", { "operation": "create_entity", "input": made }, { "as": "owner", "save": { "faro": "/id" } }]),
            json!(["POST /api/memory/call", { "operation": "create_entity", "input": other }, { "as": "owner", "save": { "other": "/id" } }]),
            person(
                "PUT /api/assistants/projects/{{faro}}",
                json!({ "version": 0, "config": profile }),
            ),
            person(
                "PUT /api/assistants/projects/{{other}}",
                json!({ "version": 0, "config": profile }),
            ),
            json!([
                "SQL INSERT INTO settings(key,value) VALUES('ai','{\"extraction\":\"claude_code\",\"extraction_model\":\"m1\",\"remote_processing_enabled\":true}') ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                null
            ]),
            person(
                "POST /api/assistants/projects/{{other}}/chat",
                json!({ "text": "PRUEBA EQUIPO AJENO" }),
            ),
            person(
                "POST /api/assistants/projects/{{faro}}/chat",
                json!({ "text": "PRUEBA EQUIPO" }),
            ),
            person(
                "POST /api/assistants/projects/{{faro}}/chat",
                json!({ "text": "PRUEBA EQUIPO APAGAR" }),
            ),
            person("PUT /api/modules/agents", json!({ "enabled": true })),
            person(
                "POST /api/assistants/projects/{{faro}}/chat",
                json!({ "text": "PRUEBA EQUIPO REVISAR" }),
            ),
        ];
        // The turn of APAGAR waits while the person turns the agents off.
        let mut switching = Side::new(port, &folder_path);
        switching.enter();
        let ended = std::sync::atomic::AtomicBool::new(false);
        let (seen, switched) = std::thread::scope(|scope| {
            let switched = scope.spawn(|| {
                let waiting = folder_path.join("off");
                while !waiting.exists() {
                    if ended.load(Ordering::SeqCst) {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                let step = person("PUT /api/modules/agents", json!({ "enabled": false }));
                let answer = switching.ask(&JsValue::from(&step));
                std::fs::write(folder_path.join("off.done"), "").unwrap();
                Some(answer)
            });
            // A failed request also ends the wait of the other thread.
            let seen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let asked = asked.iter();
                let answers = asked.map(|step| side.ask(&JsValue::from(step)));
                answers.collect::<Vec<String>>()
            }));
            ended.store(true, Ordering::SeqCst);
            let seen = seen.unwrap_or_else(|failed| std::panic::resume_unwind(failed));
            (seen, switched.join().unwrap())
        });
        program.leave();
        let told = std::fs::read_to_string(folder_path.join("told")).unwrap_or_default();
        // The ids of the workspaces have the path inside.
        let workspace = Regex::new(r"(?<=virtual:)[\w-]{20,}").unwrap();
        let told = workspace.replace_all_with(&told, |found| {
            let path = URL_SAFE_NO_PAD.decode(&told[found.range()]).unwrap();
            String::from_utf8(path).unwrap()
        });
        let told = told.replace(folder_path.to_str().unwrap(), "FOLDER");
        let logs: Vec<String> = std::fs::read_dir(&fake)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        (seen, told, logs, switched)
    };
    let (ours, theirs) = std::thread::scope(|scope| {
        let theirs = scope.spawn(|| run(theirs(), "team-theirs"));
        (run(ours(), "team-ours"), theirs.join().unwrap())
    });
    if let Ok(kept) = std::env::var("TEAM_TRACE") {
        let trace = format!(
            "{}\n--\n{}\n== told\n{}--\n{}== files\n{:?}\n{:?}",
            ours.0.join("\n"),
            theirs.0.join("\n"),
            ours.1,
            theirs.1,
            ours.2,
            theirs.2
        );
        std::fs::write(kept, trace).unwrap();
    }
    let states = theirs.1.matches(r#"\"state\":\"launched\""#).count();
    assert!(states > 0, "nothing was launched: {}", theirs.1);
    // The member of the team was started on both sides.
    for (_, _, files, switched) in [&ours, &theirs] {
        for program in ["claude.begun", "codex.begun", "kiro-cli.begun"] {
            assert!(files.iter().any(|name| name == program), "{files:?}");
        }
        assert!(switched.is_some(), "the agents were never turned off");
    }
    // The turn during which the agents are turned off ends the same way.
    let ending = |seen: &[String]| {
        let cut = &seen[seen.len() - 3];
        let status = cut.lines().next().unwrap_or_default().to_owned();
        (status, cut.lines().last().unwrap_or_default().to_owned())
    };
    assert_eq!(ending(&ours.0), ending(&theirs.0));
    let lines = |text: &str| plain(text.lines().map(str::to_owned), false);
    assert_eq!(lines(&ours.1), lines(&theirs.1));
}

/// What the programs of the computer tell of their quota and of what they used, who reads it, and
/// what the person sees.
#[test]
fn both_servers_count_what_the_agents_use() {
    let pages = Folder::new("usage-pages");
    console(&pages.0);
    let work = Folder::new("usage-work");
    let call =
        |agent: &str, tool: &str, input: Value| called(&work.0, agent, tool, input, json!({}));
    let read = |operation: &str, input: Value| {
        person(
            "POST /api/memory/call",
            json!({ "operation": operation, "input": input }),
        )
    };
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let now = i64::try_from(clock.as_millis()).unwrap();
    let at = |minutes: i64| hub_js::iso_string(now + minutes * 60_000).unwrap();
    let daemon = |what: &str, body: Value| json!([what, body, { "as": "daemon" }]);
    const NATIVE: &str = "POST /api/memory/usage/native";
    const INSTALLED: &str = "POST /api/memory/usage/installed";
    const INGEST: &str = "POST /api/memory/usage/consumption/ingest";
    let account = "a".repeat(64);
    let whose = |agent: &str, session: bool, more: Value| {
        let mut body = json!({ "agent_id": format!("{{{{{agent}}}}}") });
        if session {
            body["native_id"] = format!("native-{agent}").into();
            body["session_key"] = agent.repeat(8).into();
        }
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        body
    };
    let bind = |started: i64, more: Value| {
        let mut body =
            json!({ "action": "bind", "provider": "anthropic", "sample_started_at": at(started) });
        body.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        body
    };
    let observe = |pool: &str, when: i64, used: i64, more: Value| {
        let mut seen = json!({
            "cli": "claude_code", "provider": "anthropic", "account_ref": account, "pool_id": pool,
            "observed_at": at(when), "expires_at": at(when + 60),
            "source": { "kind": "native", "adapter": "claude-control" },
            "windows": [{ "id": "five_hour", "unit": "percent", "used": used, "resets_at": at(200) }],
        });
        seen.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let binding = json!({
            "binding_id": "{{clau}}", "binding_version": 1, "cli": "claude_code",
            "provider": "anthropic", "account_ref": account,
        });
        json!({ "action": "observe", "binding": binding, "observation": seen })
    };
    let agents = json!([
        { "cli_kind": "claude_code" }, { "cli_kind": "claude_desktop" }, { "cli_kind": "kiro" },
    ]);
    let places = json!({ "clau": "/0/id", "desk": "/1/id", "kiro": "/2/id" });
    let machine = json!({ "hostname": "mac-uno", "os": "darwin", "daemon_version": "1.0.3" });
    let given = json!({ "daemon": "/token", "machine": "/machine/id" });
    let mut asked = vec![
        json!(["POST /api/machines/enroll", machine, { "as": "owner", "save": given }]),
        json!(["POST /api/machines/{{machine}}/agents", { "agents": agents }, { "as": "daemon", "save": places }]),
        daemon(NATIVE, whose("clau", true, bind(-60, json!({})))),
    ];
    for agent in ["clau", "desk", "kiro"] {
        asked.push(hooked(
            &work.0,
            agent,
            "SessionStart",
            json!({ "source": "startup" }),
        ));
        asked.push(call(
            agent,
            "chat_set_nick",
            json!({ "nickname": format!("Nick {agent}") }),
        ));
        asked.push(hooked(
            &work.0,
            agent,
            "Stop",
            json!({ "save": { (format!("{agent}_id")): "/session/id" } }),
        ));
    }
    asked.extend([
        call(
            "clau",
            "chat_create_channel",
            json!({ "name": "Uno", "task_key": "uno" }),
        ),
        // Who may tell it, and how.
        daemon(
            NATIVE,
            whose("clau", true, bind(-60, json!({ "account_ref": account }))),
        ),
        json!([NATIVE, whose("clau", true, bind(-60, json!({}))), { "as": "owner" }]),
        json!([NATIVE, whose("clau", true, bind(-60, json!({})))]),
        daemon(
            NATIVE,
            whose("clau", true, bind(-60, json!({ "native_id": "other" }))),
        ),
        daemon(
            NATIVE,
            whose(
                "clau",
                true,
                bind(-60, json!({ "session_key": "x".repeat(32) })),
            ),
        ),
        daemon(
            NATIVE,
            whose("clau", true, bind(-60, json!({ "agent_id": "nobody" }))),
        ),
        daemon(
            NATIVE,
            whose("clau", true, bind(-60, json!({ "provider": "openai" }))),
        ),
        daemon(NATIVE, whose("clau", true, bind(10, json!({})))),
        daemon(
            NATIVE,
            whose("clau", true, bind(-90, json!({ "account_ref": account }))),
        ),
        daemon(NATIVE, whose("clau", true, json!({ "action": "other" }))),
        daemon(NATIVE, whose("clau", true, bind(-60, json!({ "more": 1 })))),
        daemon(NATIVE, whose("clau", false, bind(-60, json!({})))),
        daemon(NATIVE, whose("desk", true, bind(-60, json!({})))),
        daemon(INSTALLED, whose("clau", true, bind(-60, json!({})))),
        daemon(
            INSTALLED,
            whose("clau", false, bind(-50, json!({ "account_ref": account }))),
        ),
        daemon(
            INSTALLED,
            whose(
                "clau",
                false,
                bind(
                    -50,
                    json!({ "profile_ref": "b".repeat(64), "account_ref": account }),
                ),
            ),
        ),
        daemon(
            INSTALLED,
            whose("clau", false, bind(-50, json!({ "profile_ref": "B" }))),
        ),
        daemon(INSTALLED, whose("desk", false, bind(-50, json!({})))),
        daemon(INSTALLED, whose("nobody", false, bind(-50, json!({})))),
        json!([INSTALLED, whose("clau", false, bind(-50, json!({}))), { "as": "owner" }]),
        daemon(INSTALLED, json!(40_000)),
        // A quota that ends and comes back, which its leader gets to know.
        daemon(
            NATIVE,
            whose("clau", true, observe("main", -40, 50, json!({}))),
        ),
        daemon(
            NATIVE,
            whose("clau", true, observe("main", -40, 50, json!({}))),
        ),
        daemon(
            NATIVE,
            whose("clau", true, observe("main", -40, 60, json!({}))),
        ),
        daemon(
            NATIVE,
            whose("clau", true, observe("main", -45, 60, json!({}))),
        ),
        daemon(
            NATIVE,
            whose(
                "clau",
                true,
                observe("main", -30, 95, json!({ "model_ids": ["m1"] })),
            ),
        ),
        daemon(
            INSTALLED,
            whose("clau", false, observe("main", -20, 100, json!({}))),
        ),
        call("clau", "usage_status", json!({})),
        call("clau", "usage_status", json!({ "cli": "claude_code" })),
        daemon(
            INSTALLED,
            whose("clau", false, observe("main", -10, 20, json!({}))),
        ),
        daemon(
            INSTALLED,
            whose(
                "clau",
                false,
                observe(
                    "other",
                    -10,
                    100,
                    json!({ "model_scope": "unknown", "reason": "nadie sabe" }),
                ),
            ),
        ),
        daemon(
            INSTALLED,
            whose(
                "clau",
                false,
                observe(
                    "main",
                    -5,
                    20,
                    json!({ "source": { "kind": "native", "adapter": "kiro-acp" } }),
                ),
            ),
        ),
        daemon(
            INSTALLED,
            whose(
                "clau",
                false,
                observe("main", -5, 20, json!({ "provider": "openai" })),
            ),
        ),
        daemon(
            INSTALLED,
            whose("kiro", false, observe("main", -5, 20, json!({}))),
        ),
        daemon(
            INSTALLED,
            whose("clau", false, observe("main", 5, 20, json!({}))),
        ),
        call(
            "clau",
            "usage_status",
            json!({ "cli": "claude_code", "model": "m1" }),
        ),
        call("clau", "chat_inbox", json!({ "unread_only": true })),
        call("clau", "usage_status", json!({ "cli": "nada" })),
        call("clau", "usage_status", json!({ "more": 1 })),
        read("usage_status", json!({})),
        read(
            "usage_status",
            json!({ "cli": "kiro", "session_key": "clau".repeat(8) }),
        ),
        read("usage_other", json!({})),
    ]);
    let used = |agent: &str, key: &str, hours: i64, more: Value| {
        let mut used = json!({
            "dedupe_key": key, "hub_session_id": format!("{{{{{agent}_id}}}}"),
            "native_session_id": format!("native-{agent}"), "cli_kind": "claude_code",
            "model": "claude-opus-5-5", "occurred_at": at(-60 * hours), "unit": "tokens", "input": 1200,
            "output": 300, "cache_write": 90, "cache_write_1h": 30, "cache_read": 5000, "credits": 0,
            "context_tokens": 100_000, "context_window": null, "context_pct": null,
            "compaction": false, "model_calls": 1, "breakdown": { "model": 300, "person": 100.5 },
            "source": "file",
        });
        used.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        used
    };
    let in_credits = json!({
        "cli_kind": "kiro", "model": null, "unit": "credits", "input": 0, "output": 0, "cache_write": 0,
        "cache_write_1h": 0, "cache_read": 0, "credits": 1.25, "breakdown": { "unknown": 1.25 },
        "source": "acp",
    });
    let batch = |agent: &str, events: Value| json!({ "agent_id": format!("{{{{{agent}}}}}"), "events": events });
    let mut resumed = batch(
        "clau",
        json!([
            used("clau", "k1", 1, json!({})),
            used(
                "clau",
                "k3",
                30,
                json!({ "model": "nuevo", "compaction": true })
            )
        ]),
    );
    resumed["cursor"] = json!({
        "hub_session_id": "{{clau_id}}", "native_session_id": "native-clau", "file_path": "/a/b.jsonl",
        "file_offset": 1234, "scan_state": { "line": 3 },
    });
    let mut foreign = batch("clau", json!([]));
    foreign["cursor"] = json!({ "hub_session_id": "x", "native_session_id": "y", "file_path": null, "file_offset": -1, "scan_state": null });
    let links = "GET /api/memory/usage/consumption/links";
    asked.extend([
        daemon(&format!("{links}?agent_id={{{{clau}}}}"), Value::Null),
        daemon(
            INGEST,
            batch(
                "clau",
                json!([
                    used("clau", "k1", 1, json!({})),
                    used("clau", "k2", 2, json!({ "context_pct": 81.5 }))
                ]),
            ),
        ),
        daemon(INGEST, resumed),
        daemon(INGEST, foreign),
        daemon(
            INGEST,
            batch("kiro", json!([used("kiro", "k4", 1, in_credits.clone())])),
        ),
        daemon(
            INGEST,
            batch("clau", json!([used("kiro", "k5", 1, in_credits)])),
        ),
        daemon(
            INGEST,
            batch("clau", json!([used("desk", "k6", 1, json!({}))])),
        ),
        daemon(INGEST, batch("desk", json!([]))),
        daemon(
            INGEST,
            batch(
                "clau",
                json!([used(
                    "clau",
                    "k7",
                    1,
                    json!({ "breakdown": { "otro": 1 }, "unit": "bytes" })
                )]),
            ),
        ),
        daemon(INGEST, json!({})),
        json!([INGEST, batch("clau", json!([])), { "as": "owner" }]),
        daemon(&format!("{links}?agent_id={{{{clau}}}}"), Value::Null),
        daemon(&format!("{links}?agent_id={{{{desk}}}}"), Value::Null),
        daemon(links, Value::Null),
        json!([format!("{links}?agent_id={{{{clau}}}}"), null]),
    ]);
    let looks = |asked: &mut Vec<Value>| {
        let path = |rest: &str| format!("GET /api/memory/usage/consumption/{rest}");
        for rest in [
            "summary",
            "summary?range=7d&group=cli",
            "summary?group=origin&range=48h",
            "summary?range=2d",
            "summary?project_id=p",
            "summary?more=1",
            "series",
            "series?range=7d&tz_offset_minutes=-180",
            "series?range=1y&tz_offset_minutes=330",
            "series?range=3y",
            "series?tz_offset_minutes=900",
            "series?tz_offset_minutes=-841",
            "series?tz_offset_minutes=1.5",
            "agent/{{clau_id}}",
            "agent/{{clau_id}}?range=7d",
            "agent/{{desk_id}}",
            "agent/{{kiro_id}}?range=12h",
            "agent/nadie",
            "agent/{{clau_id}}?range=x",
            "nada",
        ] {
            asked.push(person(&path(rest), Value::Null));
        }
        asked.push(json!([path("summary"), null]));
        for (tool, input) in [
            ("usage_self", json!({})),
            (
                "usage_self",
                json!({ "range": "48h", "detail": "breakdown" }),
            ),
            ("usage_self", json!({ "range": "7d", "detail": "series" })),
            ("usage_self", json!({ "agent": "x" })),
            ("usage_team", json!({ "range": "48h" })),
            (
                "usage_team",
                json!({ "agent": "{{clau_id}}", "detail": "breakdown" }),
            ),
            ("usage_team", json!({ "agent": "{{desk_id}}" })),
            ("usage_team", json!({ "detail": "breakdown" })),
        ] {
            asked.push(call("clau", tool, input));
        }
        asked.push(call("kiro", "usage_self", json!({})));
        asked.push(call("kiro", "usage_team", json!({})));
        asked.push(read("usage_self", json!({})));
        asked.push(call(
            "clau",
            "usage_status",
            json!({ "cli": "claude_code" }),
        ));
        asked.push(daemon(
            &format!("{links}?agent_id={{{{clau}}}}"),
            Value::Null,
        ));
        asked.push(daemon(
            INSTALLED,
            whose("clau", false, bind(-1, json!({ "account_ref": account }))),
        ));
        asked.push(read("list_entities", json!({})));
    };
    looks(&mut asked);
    for what in ["PUT /api/modules/agents", "PUT /api/collaboration"] {
        for on in [false, true] {
            asked.push(person(what, json!({ "enabled": on })));
            looks(&mut asked);
        }
    }
    let asked: Vec<JsValue> = asked.iter().map(JsValue::from).collect();
    let asked = JsValue::Array(asked);
    let programs = [
        (ours as fn() -> Command, "usage-ours"),
        (theirs, "usage-theirs"),
    ];
    let seen = programs.map(|(server, name)| {
        let (asked, pages) = (asked.clone(), pages.0.clone());
        std::thread::spawn(move || answers(server(), &Folder::new(name).0, &pages, &asked))
    });
    let [ours, theirs] = seen.map(|seen| seen.join().unwrap());
    if let Ok(kept) = std::env::var("USAGE_TRACE") {
        std::fs::write(kept, theirs.join("\n=====\n")).unwrap();
    }
    // 1.0.3 also says not to keep some refusals.
    let kept = |answers: Vec<String>| {
        let one = |answer: String| match answer.starts_with("200") {
            true => answer,
            false => answer.replace("cache-control: no-store\n", ""),
        };
        answers.into_iter().map(one).collect()
    };
    let different = compare(&asked, kept(ours), kept(theirs), false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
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
                    let began = Instant::now();
                    let done = store.work(|sql| {
                        let servers = sql.all_servers()?;
                        sql.set_setting(&key, &servers.len().to_string())
                    });
                    done.unwrap();
                    // A lock that is taken again at once never lets the other one in. On a slow
                    // disk it is held for longer.
                    let free = began.elapsed().as_millis().clamp(2, 50);
                    std::thread::sleep(Duration::from_millis(u64::try_from(free).unwrap()));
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

    let database = folder.0.join("damaged").join("hub.db");
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    std::fs::write(&database, [0xFF; 4096]).unwrap();
    let damaged = said(ours(), "damaged", port, |_| {});
    let named = format!("[core] error: no se pudo abrir {}", database.display());
    assert!(damaged.contains(&named), "{damaged}");
    assert!(damaged.contains("no lo borres"), "{damaged}");
    assert_eq!(std::fs::read(&database).unwrap(), [0xFF; 4096]);

    for (name, part) in [("no-backups", "backups"), ("no-secrets", "secrets")] {
        let memory = folder.0.join(name).join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::write(memory.join(part), "x").unwrap();
        let said = said(ours(), name, port, |_| {});
        let named = format!("Carpeta: {}", memory.join(part).display());
        assert!(said.contains(&named), "{said}");
        assert_eq!(std::fs::read_to_string(memory.join(part)).unwrap(), "x");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let closed = folder.0.join("closed-memory");
        let file = closed.join("memory/memory-v1.sqlite");
        // A first start makes the database of the memory.
        console(&pages.0);
        let first = Program::start(ours(), &closed, &pages.0, free_port());
        let limit = Instant::now() + Duration::from_secs(60);
        while !file.exists() {
            assert!(Instant::now() < limit, "no database of the memory");
            std::thread::sleep(Duration::from_millis(20));
        }
        first.leave();
        let mode = |mode| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode));
        mode(0o200).unwrap();
        let refused = said(ours(), "closed-memory", port, |_| {});
        mode(0o600).unwrap();
        let named = format!("no se pudo abrir {}", file.display());
        assert!(refused.contains(&named), "{refused}");
        assert!(refused.contains("«Restaurar un respaldo»"), "{refused}");
    }

    let memory = folder.0.join("no-memory").join("memory");
    std::fs::create_dir_all(memory.parent().unwrap()).unwrap();
    std::fs::write(&memory, "x").unwrap();
    let said = said(ours(), "no-memory", port, |_| {});
    let named = format!("Carpeta: {}", memory.display());
    assert!(said.contains(&named), "{said}");
    assert_eq!(std::fs::read_to_string(&memory).unwrap(), "x");
}

/// Any program of the person can read what another one began with.
#[cfg(unix)]
#[test]
fn its_secrets_are_not_left_in_its_environment() {
    let (pages, folder, port) = (Folder::new("env-pages"), Folder::new("env"), free_port());
    console(&pages.0);
    let program = Program::start(ours(), &folder.0, &pages.0, port);
    let shown = Command::new("ps")
        .args(["eww", "-o", "command=", "-p", &program.0.id().to_string()])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(shown.contains("AGENTHUB_LOCAL_MODE=1"), "{shown}");
    for secret in [BOOTSTRAP, UPDATE, SECRET] {
        assert!(!shown.contains(secret), "{shown}");
    }
    program.leave();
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
    let run = |server, name| answers(server, &Folder::new(name).0, &pages.0, &asked);
    let (ours, theirs) = std::thread::scope(|scope| {
        let theirs = scope.spawn(|| run(theirs(), "server-theirs"));
        (run(ours(), "server-ours"), theirs.join().unwrap())
    });
    if let Ok(kept) = std::env::var("SERVER_TRACE") {
        let steps = items(&asked).iter().map(stringify);
        let lines = steps.zip(ours.iter().zip(&theirs));
        let lines =
            lines.map(|(step, (ours, theirs))| format!("== {step}\n{ours}\n--\n{theirs}\n"));
        std::fs::write(kept, lines.collect::<String>()).unwrap();
    }
    let different = compare(&asked, ours, theirs, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}

/// What is left of a lease, and the process that answers. The hub may have some work of its own under
/// way at any moment: only more than one is what the steps leave running.
fn without_moments(answer: String) -> String {
    let mut clean = answer;
    for name in ["expires_in_ms", "remaining_ms", "pid", "jobs_nonresumable"] {
        let mark = format!("\"{name}\":");
        if let Some(at) = clean.find(&mark) {
            let start = at + mark.len();
            let digits = clean[start..].find(|c: char| !c.is_ascii_digit()).unwrap();
            assert!(digits > 0, "{clean}");
            let digits = start..start + digits;
            let held = name == "jobs_nonresumable" && !["0", "1"].contains(&&clean[digits.clone()]);
            clean.replace_range(digits, if held { "2" } else { "0" });
        }
    }
    clean
}

/// Each life of the program: what it is started with, what it is asked, and whether it leaves on
/// its own.
fn lives(server: fn() -> Command, folder: &Path, pages: &Path, asked: &JsValue) -> Vec<String> {
    let mut answers = Vec::new();
    let mut saved: HashMap<String, String> = HashMap::new();
    for life in items(asked) {
        let port = free_port();
        let mut command = server();
        let mut environment = Vec::new();
        if let Some(JsValue::Object(given)) = life.get("env") {
            environment.extend(given.iter().map(|(name, value)| {
                let value = string(Some(value)).unwrap();
                (
                    name.to_string_lossy(),
                    saved.get(&value).cloned().unwrap_or(value),
                )
            }));
        }
        command = Program::command(command, folder, pages, port);
        command.envs(environment);
        let mut program = Program::attending(command, port);
        let mut side = Side::new(port, folder);
        side.saved.extend(saved.clone());
        side.enter();
        answers.extend(
            items(life.get("asked").unwrap())
                .iter()
                .map(|step| without_moments(side.ask(step))),
        );
        saved = side.saved;
        if life.get("leaves").is_none() {
            program.leave();
            continue;
        }
        let limit = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = program.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < limit, "it is still here");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "{status}");
    }
    answers
}

/// An update and a person who leaves, from the notice to the next start.
#[test]
fn both_servers_stop_and_come_back() {
    let pages = Folder::new("stop-pages");
    console(&pages.0);
    let asked = steps("stop-steps.json");
    let programs = [
        (ours as fn() -> Command, "stop-ours"),
        (theirs, "stop-theirs"),
    ];
    let [ours, theirs] = programs
        .map(|(server, name)| {
            let (pages, asked) = (pages.0.clone(), asked.clone());
            std::thread::spawn(move || lives(server, &Folder::new(name).0, &pages, &asked))
        })
        .map(|side| side.join().unwrap());
    let all = items(&asked)
        .iter()
        .flat_map(|life| items(life.get("asked").unwrap()));
    let all = JsValue::Array(all.cloned().collect());
    let different = compare(&all, ours, theirs, false);
    let count = different.len();
    assert!(different.is_empty(), "{count}\n{}", different.join("\n"));
}

/// A module turned off and on again before the first change ends: the assistants wait for the
/// conversation in course, so the changes after the first one arrive behind it. A daemon waits for
/// its policy meanwhile.
#[cfg(unix)]
#[test]
fn both_servers_apply_changes_of_a_module_that_overlap() {
    use std::os::unix::fs::PermissionsExt;

    const OVERLAPS: [(&str, &[bool]); 7] = [
        ("assistants", &[false, true]),
        ("assistants", &[false, true, false]),
        ("memory", &[false, true]),
        ("mcp", &[false, true]),
        ("connections", &[false, true]),
        ("skills", &[false, true]),
        ("agents", &[false, true]),
    ];
    const TURN: Duration = Duration::from_millis(300);
    let pages = Folder::new("overlap-pages");
    console(&pages.0);
    let asks = |what: &str| person(what, Value::Null);
    let run = |server: Command, name: &str| {
        let folder = Folder::new(name);
        let claude = folder.0.join("tmp/claude");
        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        let answered = json!({
            "type": "result", "subtype": "success", "session_id": "s1",
            "usage": { "input_tokens": 3, "output_tokens": 6 },
            "structured_output": { "reply": "Todo en orden" },
        });
        // The call that finds `hold` says so, and takes its time even when told to stop.
        let script = format!(
            "#!/bin/sh\n/bin/cat >/dev/null\nif /bin/rm \"$HOME/hold\" 2>/dev/null; then\n\
             trap '' TERM; echo held >> \"$HOME/holding\"; /bin/sleep 5\nfi\necho '{answered}'\n"
        );
        std::fs::write(&claude, script).unwrap();
        std::fs::set_permissions(&claude, PermissionsExt::from_mode(0o755)).unwrap();

        let port = free_port();
        let program = Program::start(server, &folder.0, &pages.0, port);
        let mut side = Side::new(port, &folder.0);
        side.enter();
        let mut seen: Vec<(String, String)> = Vec::new();
        let ask = |side: &mut Side, step: &Value| {
            let answer = side.ask(&JsValue::from(step));
            (step.to_string(), answer)
        };
        let config = json!({ "active": true, "roles": ["secretary"], "repository": "" });
        let project = json!({ "operation": "create_entity", "input": { "kind": "project", "title": "Faro" } });
        let machine = json!({ "hostname": "mac-uno", "os": "darwin", "daemon_version": "1.0.3" });
        let agents =
            json!({ "agents": [{ "cli_kind": "claude_code", "config_path": "/h/.claude.json" }] });
        for step in [
            json!(["POST /api/memory/call", project, { "as": "owner", "save": { "faro": "/id" } }]),
            person(
                "PUT /api/assistants/projects/{{faro}}",
                json!({ "version": 0, "config": config }),
            ),
            person("POST /api/assistants/projects/{{faro}}/scan", json!({})),
            json!([
                "WAIT SELECT count(*)>0 AND count(*)=count(last_scan) FROM assistant_profiles",
                null
            ]),
            json!([
                "SQL INSERT INTO settings(key,value) VALUES('ai','{\"extraction\":\"claude_code\",\"extraction_model\":\"m1\",\"remote_processing_enabled\":true}') ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                null
            ]),
            json!(["POST /api/machines/enroll", machine, { "as": "owner", "save": { "daemon": "/token", "machine": "/machine/id" } }]),
            json!(["POST /api/machines/{{machine}}/agents", agents, { "as": "daemon", "save": { "agent": "/0/id" } }]),
        ] {
            seen.push(ask(&mut side, &step));
        }
        let apart = |side: &Side| Side {
            port: side.port,
            folder: side.folder.clone(),
            saved: side.saved.clone(),
            person: side.person.clone(),
            held: None,
        };
        let policy = "GET /api/sync/snapshot/{{agent}}";
        for (round, (module, changes)) in OVERLAPS.iter().enumerate() {
            let step =
                json!([policy, null, { "as": "daemon", "save": { "policy": "/snapshot_hash" } }]);
            seen.push(ask(&mut side, &step));
            std::fs::write(folder.0.join("hold"), "").unwrap();
            let text = json!({ "text": format!("¿Qué hay? {round}") });
            let chat = person("POST /api/assistants/projects/{{faro}}/chat", text);
            let waiting = json!([
                format!("{policy}?known_hash={{{{policy}}}}&wait=2"),
                null,
                { "as": "daemon" },
            ]);
            std::thread::scope(|scope| {
                let mut other = apart(&side);
                let chat = scope.spawn(move || ask(&mut other, &chat));
                let limit = Instant::now() + Duration::from_secs(30);
                let told = || std::fs::read_to_string(folder.0.join("holding")).unwrap_or_default();
                while told().lines().count() <= round {
                    assert!(Instant::now() < limit, "nobody was held");
                    std::thread::sleep(Duration::from_millis(20));
                }
                let mut other = apart(&side);
                let waiting = scope.spawn(move || ask(&mut other, &waiting));
                std::thread::sleep(TURN);
                let switches: Vec<_> = changes
                    .iter()
                    .map(|on| {
                        let what = format!("PUT /api/modules/{module}");
                        let step = person(&what, json!({ "enabled": on }));
                        let mut other = apart(&side);
                        let asked = scope.spawn(move || ask(&mut other, &step));
                        std::thread::sleep(TURN);
                        asked
                    })
                    .collect();
                // Each one answers once applied: one that answers what the last one left was
                // still in course when the last one arrived.
                let left = format!("\"{module}\":{}", changes.last().unwrap());
                for asked in switches {
                    let (step, answer) = asked.join().unwrap();
                    assert!(answer.contains(&left), "no overlap: {step}\n{answer}");
                    seen.push((step, answer));
                }
                seen.push(waiting.join().unwrap());
                seen.push(chat.join().unwrap());
            });
            let ends_off = changes.last() == Some(&false);
            let after = [
                asks("GET /api/modules"),
                json!([policy, null, { "as": "daemon" }]),
                asks("GET /api/assistants/notices"),
                asks("GET /api/assistants/settings"),
            ];
            for step in after {
                seen.push(ask(&mut side, &step));
            }
            if ends_off {
                let what = format!("PUT /api/modules/{module}");
                let step = person(&what, json!({ "enabled": true }));
                seen.push(ask(&mut side, &step));
            }
        }
        // What fails on its own, without anybody stopping it: the database refuses the review.
        for step in [
            json!([
                "SQL CREATE TRIGGER broken BEFORE UPDATE OF last_scan ON assistant_profiles WHEN new.last_scan IS NOT NULL BEGIN SELECT RAISE(ABORT,'sin lugar'); END",
                null
            ]),
            person("POST /api/assistants/projects/{{faro}}/scan", json!({})),
        ] {
            seen.push(ask(&mut side, &step));
        }
        program.leave();
        seen
    };
    let (ours, theirs) = std::thread::scope(|scope| {
        let theirs = scope.spawn(|| run(theirs(), "overlap-theirs"));
        (run(ours(), "overlap-ours"), theirs.join().unwrap())
    });
    let asked: Vec<JsValue> = ours
        .iter()
        .map(|(step, _)| JsValue::from(&json!([step, null, {}])))
        .collect();
    let answers = |seen: Vec<(String, String)>| {
        let moments = r#"(?<="lease_pid":)\d+|(?<="snapshot":")\w{64}|(?<=\d\d/\d\d · )\d\d:\d\d"#;
        let moments = Regex::new(moments).unwrap();
        let told = seen
            .into_iter()
            .map(|(_, answer)| moments.replace_all(&answer, "MOMENT").to_string());
        told.collect::<Vec<_>>()
    };
    let (ours, theirs) = (answers(ours), answers(theirs));
    if let Ok(kept) = std::env::var("OVERLAP_TRACE") {
        let lines = asked.iter().map(stringify).zip(ours.iter().zip(&theirs));
        let lines =
            lines.map(|(step, (ours, theirs))| format!("== {step}\n{ours}\n--\n{theirs}\n"));
        std::fs::write(kept, lines.collect::<String>()).unwrap();
    }
    let different = compare(&JsValue::Array(asked), ours, theirs, false);
    assert!(
        different.is_empty(),
        "{}\n{}",
        different.len(),
        different.join("\n")
    );
}
