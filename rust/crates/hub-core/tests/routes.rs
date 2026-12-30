//! The same requests to this hub and to 1.0.3, that needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use hmac::{Hmac, Mac};
use hub_contracts::ContractError;
use hub_core::catalog::reconcile::{self, Discovered};
use hub_core::catalog::retry;
use hub_core::hub::{Config, Hub};
use hub_core::routes::{ENDPOINTS, Endpoint, answer};
use hub_gateway::secrets::{EnvBackend, FileSecretBackend, SecretResolver};
use hub_js::{JsValue, parse, stringify};
use hub_mcp::network;
use hub_memory::data::{js, object, string};
use hub_memory::log::Log;
use hub_memory::{Body, Cancel, Request, Response};
use regress::Regex;
use rusqlite::types::ValueRef;
use sha2::Sha256;

const SECRET: &str = "a secret of the tests, long enough";
const REDIRECT: &str = "http://127.0.0.1:1/api/oauth/callback";

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = format!("hub-core-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A list of steps: `[what, body, {as, save, archive}]`.
fn steps(name: &str) -> JsValue {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    parse(&std::fs::read_to_string(file.join(name)).unwrap()).unwrap()
}

fn item(value: &JsValue, index: usize) -> &JsValue {
    match value {
        JsValue::Array(items) => items.get(index).unwrap_or(&JsValue::Null),
        _ => &JsValue::Null,
    }
}

fn items(value: &JsValue) -> &[JsValue] {
    match value {
        JsValue::Array(items) => items,
        _ => &[],
    }
}

fn token(payload: JsValue, algorithm: &str, secret: &str) -> String {
    let header = object([("alg", js(algorithm))]);
    let encode = |value: &JsValue| URL_SAFE_NO_PAD.encode(stringify(value));
    let signed = format!("{}.{}", encode(&header), encode(&payload));
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(signed.as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{signed}.{signature}")
}

/// Sessions that are not accepted.
fn strangers() -> HashMap<String, String> {
    let from = |fields: &[(&'static str, f64)], secret| {
        let fields = fields.iter().map(|(name, value)| (*name, js(*value)));
        let fields = [("sub", js("nobody"))].into_iter().chain(fields);
        let fields = fields.map(|(name, value)| (name.into(), value));
        token(JsValue::Object(fields.collect()), "HS256", secret)
    };
    let late = 32_503_680_000.0;
    let mut unsigned = from(&[("exp", late)], SECRET);
    unsigned.truncate(unsigned.rfind('.').unwrap() + 1);
    let all = [
        ("unsigned", unsigned),
        ("expired", from(&[("exp", 1000.0)], SECRET)),
        ("future", from(&[("exp", late), ("nbf", late)], SECRET)),
        ("foreign", from(&[("exp", late)], "another secret")),
        ("unknown", from(&[("exp", late)], SECRET)),
    ];
    all.map(|(name, token)| (name.to_owned(), token)).into()
}

struct Ours {
    hub: Arc<Hub>,
    saved: HashMap<String, String>,
}

impl Ours {
    fn open(folder: &Path, hostname: &str, user_name: &str) -> Self {
        let hub = Hub::open(Config {
            database: folder.join("hub.db"),
            session_secret: SECRET.to_owned(),
            session_seconds: 3600,
            oauth_directory: folder.join("oauth"),
            oauth_redirect_url: REDIRECT.to_owned(),
            hostname: hostname.to_owned(),
            user_name: user_name.to_owned(),
            long_poll: Duration::from_secs(2),
            // Never the keychain of who runs the tests.
            secrets: Arc::new(SecretResolver::new(vec![
                Box::new(EnvBackend::from_process()),
                Box::new(FileSecretBackend),
            ])),
            log: Arc::new(Log::new(&folder.join("hub.log"))),
        });
        let hub = hub.map_err(|error| error.to_string()).unwrap();
        let mut saved = strangers();
        saved.insert("owner".to_owned(), hub.signer.sign(&hub.owner).unwrap());
        Self {
            hub: Arc::new(hub),
            saved,
        }
    }

    fn filled(&self, value: &JsValue) -> JsValue {
        let mut text = stringify(value);
        for (name, saved) in &self.saved {
            let saved = stringify(&js(saved.as_str()));
            text = text.replace(&format!("{{{{{name}}}}}"), saved.trim_matches('"'));
        }
        parse(&text).unwrap()
    }

    fn database(&self) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(&self.hub.config.database).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db
    }

    fn rows(&self, query: &str) -> JsValue {
        let db = self.database();
        let mut statement = db.prepare(query).unwrap();
        let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let rows = statement.query_map([], |row| {
            let cell = |index| match row.get_ref_unwrap(index) {
                ValueRef::Null => JsValue::Null,
                ValueRef::Integer(value) => js(value as f64),
                ValueRef::Real(value) => js(value),
                ValueRef::Text(text) | ValueRef::Blob(text) => {
                    js(String::from_utf8_lossy(text).into_owned())
                }
            };
            let cells = names.iter().enumerate();
            let cells = cells.map(|(index, name)| (name.as_str().into(), cell(index)));
            Ok(JsValue::Object(cells.collect()))
        });
        JsValue::Array(rows.unwrap().map(|row| row.unwrap()).collect())
    }

    fn probe(&self, found: &JsValue) {
        let text = |value: &JsValue, name| string(value.get(name)).unwrap_or_default();
        let error = text(found, "error");
        let tools = found.get("tools").map_or(&[][..], items).iter();
        let tools = tools.map(|tool| Discovered {
            name: text(tool, "name"),
            title: text(tool, "title"),
            description: text(tool, "description"),
            input_schema: tool.get("input_schema").unwrap().clone(),
        });
        let tools: Vec<_> = tools.collect();
        let done = self.hub.store.work(|sql| {
            let server = sql.server(&text(found, "server"))?.unwrap();
            if error.is_empty() {
                return reconcile::apply(sql, &server, &tools);
            }
            reconcile::failed(sql, &server, &error)
        });
        done.map_err(|error| error.to_string()).unwrap();
    }

    /// The answer and what it saves.
    async fn ask(&self, step: &JsValue) -> (JsValue, Vec<(String, String)>) {
        let what = string(Some(item(step, 0))).unwrap();
        let (body, more) = (item(step, 1), item(step, 2));
        let plain = |value| (JsValue::Array(vec![js(200.0), value]), Vec::new());
        match what.as_str() {
            "sql" => {
                let query = string(Some(body)).unwrap();
                self.database().execute(&query, []).unwrap();
                return plain(JsValue::Null);
            }
            "setting" => {
                let [name, value] = [0, 1].map(|index| string(Some(item(body, index))).unwrap());
                let done = self.hub.store.work(|sql| sql.set_setting(&name, &value));
                done.map_err(|error| error.to_string()).unwrap();
                return plain(JsValue::Null);
            }
            "rows" => return plain(self.rows(&string(Some(body)).unwrap())),
            "probe" => {
                self.probe(body);
                return plain(JsValue::Null);
            }
            "retry" => {
                let done = retry::round(&self.hub).await;
                done.map_err(|error| error.to_string()).unwrap();
                return plain(JsValue::Null);
            }
            "browser" => {
                let url = string(Some(body)).unwrap();
                let client = network::loopback_client().unwrap();
                let answer = client.get(url).send().await.unwrap();
                let answer = parse(&answer.text().await.unwrap()).unwrap();
                let saved = saved(&answer, more);
                return (plain(answer).0, saved);
            }
            "session" => {
                let id = string(Some(item(body, 1))).unwrap();
                let saved = string(Some(item(body, 0))).unwrap();
                let session = self.hub.signer.sign(&id).unwrap();
                return (plain(JsValue::Null).0, vec![(saved, session)]);
            }
            "copies" => {
                let files = std::fs::read_dir(self.hub.config.database.parent().unwrap());
                let names = files.unwrap().map(|file| file.unwrap().file_name());
                let copies = names.filter(|name| name.to_string_lossy().ends_with(".bak"));
                return plain(js(copies.count()));
            }
            "later" => {
                tokio::time::sleep(Duration::from_millis(300)).await;
                return plain(Box::pin(self.ask(body)).await.0);
            }
            _ => {}
        }
        let session = match more.get("as") {
            None => Some("owner".to_owned()),
            Some(name) => string(Some(name)),
        };
        let session = session.map(|name| self.saved.get(&name).cloned().unwrap_or(name));
        let (endpoint, mut request) = matched(&what);
        let session = session.map(|token| ("authorization".to_owned(), format!("Bearer {token}")));
        request.headers.extend(session);
        if let Some(JsValue::Object(headers)) = more.get("headers") {
            let headers = headers.iter();
            let headers =
                headers.map(|(name, value)| (name.to_string_lossy(), string(Some(value)).unwrap()));
            request.headers.extend(headers);
        }
        request.body = (*body != JsValue::Null).then(|| body.clone());
        let archive = string(more.get("archive")).unwrap_or_default();
        let archive = STANDARD.decode(archive).unwrap();
        let answer = answer(self.hub.clone(), endpoint, request, archive).await;
        let answer = answer.unwrap_or_else(|error| {
            let error: ContractError = error.into();
            Response::json(error.status, hub_core::routes::refusal(&error))
        });
        let saved = match &answer.body {
            Body::Json(value) => saved(value, more),
            _ => Vec::new(),
        };
        (seen(answer), saved)
    }

    async fn all(&mut self, asked: &JsValue) -> Vec<JsValue> {
        let mut answers = Vec::new();
        for step in items(asked) {
            if string(Some(item(step, 0))).as_deref() == Some("together") {
                let together = items(item(step, 1)).iter().map(|step| self.filled(step));
                let together: Vec<_> = together.collect();
                let (one, other) = tokio::join!(self.ask(&together[0]), self.ask(&together[1]));
                answers.push(JsValue::Array(vec![one.0, other.0]));
                continue;
            }
            let (answer, saved) = self.ask(&self.filled(step)).await;
            self.saved.extend(saved);
            answers.push(answer);
        }
        answers
    }
}

fn at(value: &JsValue, pointer: &str) -> String {
    let found = pointer
        .split('/')
        .skip(1)
        .fold(value, |value, key| match key.parse() {
            Ok(index) => item(value, index),
            Err(_) => value.get(key).unwrap_or(&JsValue::Null),
        });
    string(Some(found)).unwrap_or_default()
}

/// What `save` asks to keep of an answer, by its name.
fn saved(answer: &JsValue, more: &JsValue) -> Vec<(String, String)> {
    let Some(JsValue::Object(names)) = more.get("save") else {
        return Vec::new();
    };
    let pointer = |pointer| string(Some(pointer)).unwrap();
    let names = names.iter();
    let names = names.map(|(name, at_)| (name.to_string_lossy(), at(answer, &pointer(at_))));
    names.collect()
}

/// The content of a file goes in base64 and with its headers, as in the reference program.
fn seen(answer: Response) -> JsValue {
    let header = |name: &str| {
        let found = answer
            .headers
            .iter()
            .find(|(own, _)| own.eq_ignore_ascii_case(name));
        found.map_or(JsValue::Null, |(_, value)| js(value.as_str()))
    };
    let headers = ["content-type", "content-disposition"].map(header);
    let status = js(f64::from(answer.status));
    JsValue::Array(match answer.body {
        Body::Empty => vec![status, JsValue::Null],
        Body::Json(value) => vec![status, value],
        Body::Bytes(content) => {
            let page = string(Some(&headers[0])).is_some_and(|kind| kind.starts_with("text/html"));
            let content = match page {
                true => String::from_utf8(content).unwrap(),
                false => STANDARD.encode(content),
            };
            vec![status, js(content), JsValue::Array(headers.into())]
        }
        Body::File(_) => panic!(),
    })
}

/// What the archives of an answer have inside: each side compresses in its own way.
fn unzipped(answer: &JsValue) -> JsValue {
    let kind = string(Some(item(item(answer, 2), 0)));
    if kind.as_deref() != Some("application/zip") {
        return answer.clone();
    }
    let archive = STANDARD
        .decode(string(Some(item(answer, 1))).unwrap())
        .unwrap();
    let long = |at: usize| u32::from_le_bytes(archive[at..at + 4].try_into().unwrap()) as usize;
    let short = |at: usize| u16::from_le_bytes(archive[at..at + 2].try_into().unwrap()) as usize;
    let end = archive.len() - 22;
    let mut at = long(end + 16);
    let mut files = vec![
        item(answer, 0).clone(),
        item(answer, 2).clone(),
        js(short(end + 10)),
    ];
    while at < end {
        let (name, local) = (at + 46..at + 46 + short(at + 28), long(at + 42));
        let start = local + 30 + short(local + 26) + short(local + 28);
        let packed = &archive[start..start + long(at + 20)];
        let mut content = String::new();
        flate2::read::DeflateDecoder::new(packed)
            .read_to_string(&mut content)
            .unwrap();
        assert_eq!(content.len(), long(at + 24));
        // Versions, flags, method, checksum and permissions. Not the time nor the packed size.
        let same = [
            &archive[at..at + 12],
            &archive[at + 16..at + 20],
            &archive[at + 24..at + 42],
        ];
        assert_eq!(archive[local + 4..local + 28], archive[at + 6..at + 30]);
        files.push(js(
            String::from_utf8_lossy(&archive[name.clone()]).into_owned()
        ));
        files.push(js(STANDARD.encode(same.concat())));
        files.push(js(content));
        at = name.end;
    }
    JsValue::Array(files)
}

fn matched(what: &str) -> (&'static Endpoint, Request) {
    let (method, url) = what.split_once(' ').unwrap();
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let query = query.split('&').filter_map(|pair| pair.split_once('='));
    let query = query.map(|(key, value)| (key.into(), js(value.replace("%20", " "))));
    let params = |endpoint: &Endpoint| {
        let (ours, theirs) = (endpoint.path.split('/'), path.split('/'));
        if endpoint.method != method || ours.clone().count() != theirs.clone().count() {
            return None;
        }
        let mut params = Vec::new();
        let same = ours.zip(theirs).all(|(ours, theirs)| {
            let name = ours.strip_prefix(':');
            params.extend(name.map(|name| (name.to_owned(), theirs.to_owned())));
            name.is_some() || ours == theirs
        });
        same.then_some(params)
    };
    let mut all = ENDPOINTS.iter().copied().flatten();
    let found = all.find_map(|endpoint| Some((endpoint, params(endpoint)?)));
    let (endpoint, params) = found.unwrap_or_else(|| panic!("{what}"));
    let request = Request {
        params,
        query: JsValue::Object(query.collect()),
        headers: Vec::new(),
        body: None,
        actor: None,
        cancel: Cancel::never(),
    };
    (endpoint, request)
}

/// Without what is different in every run: the instants, and the ids and hashes by their order of
/// appearance when they are not `shared`.
fn plain(answers: &[JsValue], shared: bool) -> Vec<String> {
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?<time>\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z)",
            r"|(?<id>[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12})",
            r"|(?<hash>\b[0-9a-f]{64}\b)|(?<token>ahd_[\w-]{43}|(?<=code_challenge=)[\w-]{43}|(?<=\bstate\W{1,3})[\w-]{32}|eyJ[\w-]+\.[\w-]+\.[\w-]+)",
        ))
        .unwrap()
    });
    let mut known: HashMap<String, usize> = HashMap::new();
    let clean = |answer: &JsValue| {
        let text = stringify(&unzipped(answer));
        let (mut clean, mut end) = (String::new(), 0);
        for found in VARIABLE.find_iter(&text) {
            if shared && !text[..found.start()].ends_with(r#""generated_at":""#) {
                continue;
            }
            clean.push_str(&text[end..found.start()]);
            end = found.end();
            if found.named_group("time").is_some() {
                clean.push_str("TIME");
                continue;
            }
            let next = known.len();
            let value = text[found.range()].to_owned();
            let number = known.entry(value).or_insert(next);
            clean.push_str(&format!("VALUE{number}"));
        }
        clean + &text[end..]
    };
    answers.iter().map(clean).collect()
}

struct World {
    name: String,
    asked: JsValue,
    /// Migrations and rows of the database it starts with.
    before: Option<(usize, Vec<String>)>,
    /// What its steps can name.
    given: Vec<(&'static str, String)>,
    /// Both sides open copies of the same database: the ids have to be the same too.
    shared: bool,
}

impl World {
    fn new(name: &str, asked: JsValue) -> Self {
        Self {
            name: name.to_owned(),
            asked,
            before: None,
            given: Vec::new(),
            shared: false,
        }
    }
}

/// The two folders of a world.
struct Pair {
    ours: Folder,
    theirs: Folder,
}

impl Pair {
    fn new(name: &str) -> Self {
        Self {
            ours: Folder::new(&format!("{name}-ours")),
            theirs: Folder::new(&format!("{name}-theirs")),
        }
    }
}

fn theirs(worlds: &[(World, Pair)]) -> JsValue {
    let text = |path: &Path| js(path.to_str().unwrap());
    let input = worlds.iter().map(|(world, pair)| {
        let settings = object([
            ("databasePath", text(&pair.theirs.0.join("hub.db"))),
            ("oauthDir", text(&pair.theirs.0.join("oauth"))),
            ("jwtSecret", js(SECRET)),
            ("accessTokenTtlSeconds", js(3600.0)),
            ("oauthRedirectUrl", js(REDIRECT)),
            ("starterCatalog", js(false)),
            ("syncLongPollSeconds", js(2.0)),
            ("localMode", js(false)),
        ]);
        let given = world.given.iter();
        let given = given.map(|(name, value)| ((*name).to_owned(), value.clone()));
        let saved = strangers().into_iter().chain(given);
        let saved = saved.map(|(name, token)| (name.as_str().into(), js(token)));
        let before = world.before.as_ref().map(|(version, rows)| {
            object([
                ("version", js(*version)),
                (
                    "rows",
                    JsValue::Array(rows.iter().map(|row| js(row.as_str())).collect()),
                ),
                ("copy", text(&pair.ours.0.join("hub.db"))),
            ])
        });
        object([
            ("settings", settings),
            ("saved", JsValue::Object(saved.collect())),
            ("asked", world.asked.clone()),
            ("before", before.unwrap_or(JsValue::Null)),
        ])
    });
    let input = JsValue::Array(input.collect());
    let file = worlds[0].1.theirs.0.join("asked.json");
    std::fs::write(&file, stringify(&input)).unwrap();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new("node")
        .arg(crates.join("tests/fixtures/core-reference.mjs"))
        .arg(&file)
        .env("REPOSITORY", crates.join("../../.."))
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success());
    parse(&String::from_utf8(output.stdout).unwrap()).unwrap()
}

/// What this side says of a failure and 1.0.3 left out.
const CLEARER: [&str; 2] = [
    ": no se pudo conectar",
    "el servidor de autorización respondió invalid_grant: ",
];

/// Asks both sides and compares each answer. The statuses of the answers of each world.
async fn compare(worlds: &[(World, Pair)]) -> Vec<Vec<u16>> {
    let theirs = theirs(worlds);
    let text = |name| string(theirs.get(name)).unwrap();
    let (hostname, username) = (text("hostname"), text("username"));
    let (mut different, mut statuses) = (Vec::new(), Vec::new());
    for (index, (world, pair)) in worlds.iter().enumerate() {
        let mut hub = Ours::open(&pair.ours.0, &hostname, &username);
        let given = world.given.iter();
        let given = given.map(|(name, value)| ((*name).to_owned(), value.clone()));
        hub.saved.extend(given);
        let ours = hub.all(&world.asked).await;
        let status = |answer: &JsValue| match item(answer, 0) {
            JsValue::Number(status) => *status as u16,
            _ => 0,
        };
        statuses.push(ours.iter().map(status).collect());
        let mut ours = plain(&ours, world.shared);
        for said in &mut ours {
            *said = CLEARER
                .iter()
                .fold(said.clone(), |said, more| said.replace(more, ""));
        }
        let theirs = plain(
            items(item(theirs.get("answers").unwrap(), index)),
            world.shared,
        );
        assert_eq!(ours.len(), theirs.len());
        for (step, (ours, theirs)) in ours.iter().zip(&theirs).enumerate() {
            if ours != theirs {
                let asked: String = stringify(item(&world.asked, step))
                    .chars()
                    .take(600)
                    .collect();
                let name = &world.name;
                different.push(format!("{name} {step} {asked}\n  {ours}\n  {theirs}"));
            }
        }
    }
    assert!(
        different.is_empty(),
        "{}\n{}",
        different.len(),
        different.join("\n")
    );
    statuses
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_answers() {
    let world = |name: &str| {
        let asked = steps(&format!("{name}-steps.json"));
        (World::new(name, asked), Pair::new(name))
    };
    compare(&[world("people"), world("catalog"), world("clients")]).await;
}

/// The synthetic servers, that both sides ask one after the other.
struct Servers {
    process: Child,
    port: String,
    folder: Folder,
}

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/servers.mjs")
}

impl Servers {
    fn start(name: &str) -> Self {
        let mut process = Command::new("node")
            .arg(script())
            .arg("http")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        let output = process.stdout.take().unwrap();
        BufReader::new(output).read_line(&mut port).unwrap();
        let port = port.trim().to_owned();
        let folder = Folder::new(name);
        std::fs::write(folder.0.join("key"), "synthetic value\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let private = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(folder.0.join("key"), private).unwrap();
        }
        Self {
            process,
            port,
            folder,
        }
    }

    fn world(&self, name: &str) -> (World, Pair) {
        let mut world = World::new(name, steps(&format!("{name}-steps.json")));
        let text = |path: &Path| path.to_str().unwrap().to_owned();
        world.given = vec![
            ("port", self.port.clone()),
            ("script", text(&script())),
            ("folder", text(&self.folder.0)),
            (
                "reference",
                format!("file://{}", text(&self.folder.0.join("key"))),
            ),
            ("module", "module_mcp_enabled".to_owned()),
        ];
        (world, Pair::new(name))
    }
}

impl Drop for Servers {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_servers_answer_the_same() {
    let servers = Servers::start("servers-given");
    compare(&[servers.world("servers")]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_accounts_are_authorized_the_same() {
    let servers = Servers::start("accounts-given");
    compare(&[servers.world("accounts")]).await;
}

/// Each side opens what the other wrote, before anything of it was changed by hand.
#[tokio::test(flavor = "multi_thread")]
async fn each_reads_the_database_of_the_other() {
    let all = steps("clients-steps.json");
    let what = |step: &&JsValue| string(Some(item(step, 0))).unwrap();
    let written = items(&all).iter().take_while(|step| what(step) != "sql");
    let written = written.filter(|step| what(step) != "together").cloned();
    let written = World::new("written", JsValue::Array(written.collect()));
    let worlds = [(written, Pair::new("written"))];
    compare(&worlds).await;
    let read = parse(
        r#"[
        ["GET /api/machines", null, { "save": { "claude": "/0/agents/0/id" } }],
        ["GET /api/catalog/servers"],
        ["GET /api/catalog/skills"],
        ["GET /api/policy/matrix"],
        ["GET /api/policy/snapshot/{{claude}}", null, { "save": { "hash": "/snapshot_hash" } }],
        ["GET /api/policy/snapshot/{{claude}}?known_hash={{hash}}"],
        ["GET /api/local/overview"],
        ["GET /api/local/pending-restarts"],
        ["GET /api/identity/users"],
        ["GET /api/audit/events"],
        ["GET /api/audit/tool-calls"],
        ["GET /api/audit/verify"],
        ["copies"]
    ]"#,
    )
    .unwrap();
    let of = |written: &Folder, name: &str| {
        let mut world = World::new(name, read.clone());
        world.shared = true;
        let pair = Pair::new(name);
        for folder in [&pair.ours, &pair.theirs] {
            std::fs::copy(written.0.join("hub.db"), folder.0.join("hub.db")).unwrap();
        }
        (world, pair)
    };
    let written = &worlds[0].1;
    let statuses = compare(&[
        of(&written.ours, "by-ours"),
        of(&written.theirs, "by-theirs"),
    ])
    .await;
    let mut expected = vec![200; items(&read).len()];
    expected[5] = 304;
    assert_eq!(statuses, [expected.clone(), expected]);
}

/// A database of each earlier version, with something in it.
#[tokio::test(flavor = "multi_thread")]
async fn every_earlier_schema_is_brought_up_to_date() {
    let id = |n: usize| format!("00000000-0000-4000-8000-{n:012}");
    let at = "2026-01-01T00:00:00.000Z";
    let (org, user, machine, agent, server) = (id(1), id(2), id(3), id(4), id(5));
    let rows = vec![
        format!("INSERT INTO organizations VALUES('{org}','local','Local','{at}','{at}')"),
        format!(
            "INSERT INTO users(id,organization_id,email,full_name,password_hash,org_role,created_at,updated_at) \
             VALUES('{user}','{org}','ana@mac','Ana','!','owner','{at}','{at}')"
        ),
        format!(
            "INSERT INTO machines(id,user_id,hostname,created_at,updated_at) VALUES('{machine}','{user}','mac','{at}','{at}')"
        ),
        format!(
            "INSERT INTO agent_instances(id,machine_id,cli_kind,created_at,updated_at) VALUES('{agent}','{machine}','kiro','{at}','{at}')"
        ),
        format!(
            "INSERT INTO mcp_servers(id,user_id,slug,display_name,transport,url,created_at,updated_at) \
             VALUES('{server}','{user}','uno','Uno','http','https://example.com','{at}','{at}')"
        ),
        format!(
            "INSERT INTO skills(id,user_id,slug,display_name,content_hash,created_at,updated_at) \
             VALUES('{}','{user}','nota','Nota','h','{at}','{at}')",
            id(6)
        ),
        format!(
            "INSERT INTO exposure_rules(id,user_id,resource_type,resource_id,state,created_at,updated_at) \
             VALUES('{}','{user}','mcp_server','{server}','off','{at}','{at}')",
            id(7)
        ),
    ];
    let asked = parse(
        r#"[
        ["copies"],
        ["rows", "SELECT id FROM schema_migrations ORDER BY id"],
        ["rows", "SELECT m.name AS t,p.* FROM sqlite_schema m,pragma_table_info(m.name) p WHERE m.type='table' ORDER BY m.name,p.cid"],
        ["rows", "SELECT m.name AS t,p.* FROM sqlite_schema m,pragma_foreign_key_list(m.name) p WHERE m.type='table' ORDER BY m.name,p.id,p.seq"],
        ["rows", "SELECT m.name AS t,p.name,p.\"unique\",p.partial,c.seqno,c.name AS c FROM sqlite_schema m,pragma_index_list(m.name) p,pragma_index_info(p.name) c WHERE m.type='table' ORDER BY m.name,p.name,c.seqno"],
        ["GET /api/auth/me"],
        ["GET /api/machines"],
        ["GET /api/catalog/servers"],
        ["GET /api/catalog/skills"],
        ["GET /api/policy/matrix"],
        ["GET /api/local/overview"]
    ]"#,
    )
    .unwrap();
    let world = |version: usize| {
        let name = format!("version-{version}");
        let mut world = World::new(&name, asked.clone());
        world.before = Some((version, rows.clone()));
        world.shared = true;
        (world, Pair::new(&name))
    };
    let worlds: Vec<_> = (1..=8).map(world).collect();
    for statuses in compare(&worlds).await {
        assert!(statuses.iter().all(|status| *status == 200));
    }
}

/// 1.0.3 checks the name and the transport of an edit and does not save them.
#[tokio::test]
async fn an_edit_saves_the_name_and_the_transport() {
    let folder = Folder::new("edit");
    let mut hub = Ours::open(&folder.0, "mac", "ana");
    let asked = parse(
        r#"[
        ["POST /api/catalog/servers", { "slug": "uno", "display_name": "Uno", "transport": "http", "url": "https://example.com" }, { "save": { "uno": "/id" } }],
        ["PATCH /api/catalog/servers/{{uno}}", { "display_name": "Dos", "transport": "stdio", "command": "x" }],
        ["PATCH /api/catalog/servers/{{uno}}", { "auth": "oauth" }],
        ["PATCH /api/catalog/servers/{{uno}}", { "auth": "oauth", "transport": "http" }],
        ["rows", "SELECT display_name,transport,auth FROM mcp_servers"],
        ["GET /api/auth/providers", null, { "as": null }]
    ]"#,
    );
    let answers = hub.all(&asked.unwrap()).await;
    let statuses: Vec<String> = answers.iter().map(|one| stringify(item(one, 0))).collect();
    assert_eq!(statuses, ["201", "200", "422", "200", "200", "200"]);
    let saved = stringify(item(&answers[4], 1));
    assert_eq!(
        saved,
        r#"[{"display_name":"Dos","transport":"http","auth":"oauth"}]"#
    );
    let providers = stringify(item(&answers[5], 1));
    assert!(providers.starts_with(r#"{"password_enabled":false,"#));
}

/// A ZIP written by hand, with what no program writes.
#[derive(Clone)]
struct Entry {
    name: Vec<u8>,
    data: Vec<u8>,
    deflated: bool,
    flags: u16,
    method: Option<u16>,
    crc: Option<u32>,
    size: Option<u32>,
    attributes: u32,
}

fn entry(name: &str, data: &str) -> Entry {
    Entry {
        name: name.into(),
        data: data.into(),
        deflated: true,
        flags: 0x800,
        method: None,
        crc: None,
        size: None,
        attributes: 0,
    }
}

fn zipped(entries: &[Entry], comment: &str) -> Vec<u8> {
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for entry in entries {
        let at = out.len() as u32;
        let packed = if entry.deflated {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
            encoder.write_all(&entry.data).unwrap();
            encoder.finish().unwrap()
        } else {
            entry.data.clone()
        };
        let mut crc = Crc::new();
        crc.update(&entry.data);
        let method = entry.method.unwrap_or(if entry.deflated { 8 } else { 0 });
        let mut same = Vec::new();
        same.extend(
            [20u16, entry.flags, method, 0, 0]
                .map(u16::to_le_bytes)
                .concat(),
        );
        let size = entry.size.unwrap_or(entry.data.len() as u32);
        let sizes = [entry.crc.unwrap_or(crc.sum()), packed.len() as u32, size];
        same.extend(sizes.map(u32::to_le_bytes).concat());
        same.extend((entry.name.len() as u16).to_le_bytes());
        same.extend([0, 0]);
        out.extend(b"PK\x03\x04");
        out.extend(&same);
        out.extend(&entry.name);
        out.extend(packed);
        central.extend(b"PK\x01\x02\x14\0");
        central.extend(&same);
        central.extend([0; 6]);
        central.extend(entry.attributes.to_le_bytes());
        central.extend(at.to_le_bytes());
        central.extend(&entry.name);
    }
    let count = entries.len() as u16;
    let (at, length) = (out.len() as u32, central.len() as u32);
    out.extend(central);
    out.extend(b"PK\x05\x06");
    out.extend([0, 0, count, count].map(u16::to_le_bytes).concat());
    out.extend([length, at].map(u32::to_le_bytes).concat());
    out.extend((comment.len() as u16).to_le_bytes());
    out.extend(comment.as_bytes());
    out
}

/// xorshift64*: the archives are the same in every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % sides
    }
}

fn import(archive: &[u8], query: &str) -> JsValue {
    let what = js(format!("POST /api/catalog/skills/import{query}"));
    let archive = object([("archive", js(STANDARD.encode(archive)))]);
    JsValue::Array(vec![what, JsValue::Null, archive])
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_archives() {
    let text = |name: &str| format!("---\nname: {name}\ndescription: Una skill\n---\n\nCuerpo\n");
    let good = |name: &str| entry("SKILL.md", &text(name));
    let of = |entries: &[Entry]| import(&zipped(entries, ""), "");
    let with = |change: &dyn Fn(&mut Entry)| {
        let mut other = entry("otro.txt", "otro");
        change(&mut other);
        of(&[good("con-otro"), other])
    };
    let named = |name: &str| with(&|entry| entry.name = name.into());
    let skill = |change: &dyn Fn(&mut Entry)| {
        let mut skill = good("rota");
        change(&mut skill);
        of(&[skill])
    };
    let content = |content: &str| of(&[entry("SKILL.md", content)]);
    let archive = zipped(&[good("cortada"), entry("a/b.txt", "b")], "");
    let list = JsValue::Array(vec![js("GET /api/catalog/skills")]);
    let mut asked = vec![
        of(&[good("simple")]),
        of(&[good("simple")]),
        import(
            &zipped(&[good("simple")], ""),
            "?slug=otra&display_name=%20Otra%20",
        ),
        import(&zipped(&[good("simple")], ""), "?slug=Mal"),
        import(&zipped(&[good("simple")], ""), "?slug=x&raro=1"),
        import(&zipped(&[good("comentada")], "PK\x05\x06 nota"), ""),
        of(&[
            entry("__MACOSX/._x", "x"),
            entry("carpeta/", ""),
            entry("carpeta/zeta.txt", "z"),
            entry("carpeta/SKILL.md", &text("en-carpeta")),
            entry("carpeta/ref/SKILL.md", "otro"),
            entry("carpeta/.DS_Store", "x"),
            entry("carpeta/Ábaco.txt", "a"),
        ]),
        of(&[
            entry("a/SKILL.md", &text("dos")),
            entry("b/SKILL.md", &text("dos")),
        ]),
        of(&[
            entry("a/SKILL.md", &text("dos")),
            entry("b/x", ""),
            entry("c", ""),
        ]),
        of(&[entry("a/b/SKILL.md", &text("honda"))]),
        of(&[entry("skill.md", &text("minuscula"))]),
        of(&[]),
        import(b"", ""),
        import(b"no es un zip, ni se parece a uno", ""),
        import(&archive[..archive.len() - 3], ""),
        content("sin frontmatter"),
        content("---\nname: x\n---\n"),
        content("---\ndescription: x\n---\n"),
        content("---\nname: No Vale\ndescription: x\n---\n"),
        content("---\nname: ' '\ndescription: x\n---\n"),
        content(
            "\u{feff}---\r\nname: con-bom\r\ntitle: \"Título\"\r\ndescription: >\r\n  Uno\r\n  dos\r\n---\r\n\r\n\r\nCuerpo\r\n",
        ),
        named("/raiz"),
        named("C:/x"),
        named("../x"),
        named("a//b"),
        named("a/./b"),
        named("a\\b"),
        named("a\0b"),
        named(""),
        named("skill.MD"),
        named("a/.."),
        with(&|entry| entry.name = vec![b'a', 0xff]),
        with(&|entry| entry.flags |= 1),
        with(&|entry| entry.attributes = 0o120_777 << 16),
        with(&|entry| entry.attributes = 0o100_644 << 16),
        with(&|entry| entry.size = Some(60 * 1024 * 1024)),
        with(&|entry| entry.size = Some(u32::MAX)),
        with(&|entry| entry.crc = Some(1)),
        of(&[
            good("nfc"),
            entry("\u{e1}.txt", ""),
            entry("a\u{301}.TXT", ""),
        ]),
        skill(&|entry| entry.crc = Some(1)),
        skill(&|entry| entry.size = Some(3)),
        skill(&|entry| entry.size = Some(600 * 1024)),
        skill(&|entry| entry.method = Some(12)),
        skill(&|entry| entry.method = Some(0)),
        skill(&|entry| entry.deflated = false),
        skill(&|entry| entry.data = b"---\nname: x\ndescription: \xff\n---\n".to_vec()),
        skill(&|entry| {
            entry.data = vec![b'a'; 3 * 1024 * 1024];
            entry.size = Some(100);
        }),
        skill(&|entry| entry.data.resize(3 * 1024 * 1024, b'a')),
        of(&(0..600)
            .map(|n| entry(&format!("{n}"), ""))
            .collect::<Vec<_>>()),
        list.clone(),
    ];
    let mut dice = Dice(20_261_230);
    for round in 0..400 {
        let mut entry = good(&format!("azar-{round}"));
        entry.deflated = round % 2 == 0;
        let mut archive = zipped(&[entry, self::entry("a/b.txt", "b")], "");
        for _ in 0..=dice.roll(3) {
            let at = dice.roll(archive.len());
            match dice.roll(4) {
                0 => archive[at] ^= 1 << dice.roll(8),
                1 => archive[at] = dice.roll(256) as u8,
                2 => drop(archive.remove(at)),
                _ => archive.insert(at, dice.roll(256) as u8),
            }
        }
        asked.push(import(&archive, ""));
    }
    asked.push(list);
    let worlds = [(
        World::new("archives", JsValue::Array(asked)),
        Pair::new("archives"),
    )];
    let statuses = compare(&worlds).await;
    let accepted = statuses[0][50..]
        .iter()
        .filter(|status| **status == 201)
        .count();
    assert!((20..380).contains(&accepted), "{accepted}");
}

/// The folder of a skill of the library, that each side reads from the disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_of_the_library_is_exported() {
    let library = Folder::new("library");
    let folder = library.0.join("gsap");
    std::fs::create_dir_all(folder.join("ref/vacía")).unwrap();
    std::fs::create_dir_all(folder.join(".git")).unwrap();
    for (name, content) in [
        ("SKILL.md", "---\nname: gsap\n---\n"),
        ("ref/Zeta.md", "z"),
        ("ref/ábaco.md", "á"),
        ("ref/beta.md", ""),
        ("Ref.md", "r"),
        (".oculto", "x"),
        (".git/config", "x"),
    ] {
        std::fs::write(folder.join(name), content).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc", folder.join("enlace")).unwrap();
    let path = |name: &str| js(library.0.join(name).to_str().unwrap());
    let skill = |slug: &str, name: &str| {
        object([
            ("slug", js(slug)),
            ("tree_hash", js("h")),
            ("source_path", path(name)),
        ])
    };
    let mut asked = items(
        &parse(
            r#"[
        ["POST /api/machines/enroll", { "hostname": "mac" }, { "save": { "daemon": "/token" } }],
        ["PUT /api/sync/external-skills", { "skills": [] }, { "as": "daemon" }],
        ["GET /api/catalog/skills", null, { "save": { "gsap": "/0/id", "nada": "/1/id" } }],
        ["GET /api/catalog/skills/{{gsap}}/zip"],
        ["GET /api/catalog/skills/{{nada}}/zip"]
    ]"#,
        )
        .unwrap(),
    )
    .to_vec();
    let skills = JsValue::Array(vec![skill("gsap", "gsap"), skill("nada", "nada")]);
    if let JsValue::Array(step) = &mut asked[1] {
        step[1] = object([("skills", skills)]);
    }
    let worlds = [(
        World::new("library", JsValue::Array(asked)),
        Pair::new("library"),
    )];
    assert_eq!(compare(&worlds).await, [[200, 200, 200, 200, 409]]);
}
