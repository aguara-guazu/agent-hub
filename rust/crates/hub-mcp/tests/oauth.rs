#![allow(clippy::unwrap_used)]

//! Differential against 1.0.1 over synthetic servers and credentials. Needs `node`, the SDK and
//! `packages/gateway/dist`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use hub_contracts::Secret;
use hub_mcp::http::AuthProvider as _;
use hub_mcp::network::remote_client;
use hub_mcp::oauth::{Callback, OAuthStore, Outcome, Provider, ProviderOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

const REDIRECT: &str = "http://127.0.0.1:8765/api/oauth/callback";

struct World {
    _server: Child,
    origin: String,
    dir: PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

async fn world(name: &str) -> World {
    let built = repository().join("packages/gateway/dist/oauth.js");
    assert!(
        built.exists(),
        "falta {}: corré `npm run build` en la raíz del repositorio antes de las pruebas",
        built.display()
    );
    let mut server = Command::new("node")
        .arg(fixture("oauth-server.mjs"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let ports: Vec<u16> = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    let dir = std::env::temp_dir().join(format!("hub-mcp-oauth-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    World {
        _server: server,
        origin: format!("http://127.0.0.1:{}", ports[0]),
        dir,
    }
}

impl World {
    fn server_url(&self) -> String {
        format!("{}/mcp", self.origin)
    }

    async fn configure(&self, config: Value) {
        remote_client()
            .unwrap()
            .post(format!("{}/__config", self.origin))
            .body(config.to_string())
            .send()
            .await
            .unwrap();
    }

    async fn log(&self) -> Vec<Value> {
        let response = remote_client()
            .unwrap()
            .get(format!("{}/__log", self.origin))
            .send()
            .await
            .unwrap();
        serde_json::from_str(&response.text().await.unwrap()).unwrap()
    }

    fn provider(&self, interactive: bool) -> Provider {
        Provider::new(self.options(interactive)).unwrap()
    }

    fn options(&self, interactive: bool) -> ProviderOptions {
        ProviderOptions {
            store: OAuthStore::new(&self.dir),
            server_id: "server-1".into(),
            server_url: self.server_url(),
            redirect_url: REDIRECT.into(),
            interactive,
            client: remote_client().unwrap(),
            headers: vec![("x-key".into(), Secret::new("synthetic-key"))],
        }
    }

    async fn original(&self, interactive: bool, code: Option<&str>) -> Value {
        let mut input = json!({
            "dir": self.dir,
            "serverUrl": self.server_url(),
            "redirectUrl": REDIRECT,
            "interactive": interactive,
            "headers": { "x-key": "synthetic-key" },
        });
        if let Some(code) = code {
            input["code"] = code.into();
        }
        let output = Command::new("node")
            .arg(fixture("sdk-oauth.mjs"))
            .arg(input.to_string())
            .env("REPOSITORY", repository())
            .output()
            .await
            .unwrap();
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// What the browser would bring back.
    async fn code(&self, authorization_url: &str) -> String {
        let response = remote_client()
            .unwrap()
            .get(authorization_url)
            .send()
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
        body["code"].as_str().unwrap().to_owned()
    }

    /// The return of the browser for the authorization that is pending.
    fn callback<'a>(&self, code: &'a str) -> Callback<'a> {
        let state = self.file()["state"].as_str().unwrap_or_default().to_owned();
        Callback {
            code,
            state: state.leak(),
        }
    }

    async fn violations(&self) -> Vec<Value> {
        let response = remote_client()
            .unwrap()
            .get(format!("{}/__violations", self.origin))
            .send()
            .await
            .unwrap();
        serde_json::from_str(&response.text().await.unwrap()).unwrap()
    }

    fn file(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.dir.join("server-1.json")).unwrap()).unwrap()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.dir.join("server-1.json")).unwrap()
    }
}

/// Order of the keys and every value that is not a timestamp or a random one.
fn shape(mut record: Value) -> String {
    for key in ["updated_at", "tokens_saved_at", "state", "code_verifier"] {
        if let Some(value) = record.get_mut(key) {
            *value = "?".into();
        }
    }
    // Only Rust records who the credentials belong to.
    for key in ["tokens", "client_information"] {
        if let Some(Value::Object(entries)) = record.get_mut(key) {
            entries.shift_remove("issuer_origin");
        }
    }
    if let Value::Object(entries) = &mut record {
        entries.shift_remove("pending_issuer");
    }
    record.to_string()
}

fn parameters(url: &str) -> Vec<(String, String)> {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .map(|(name, value)| match name.as_str() {
            "state" | "code_challenge" => (name, "?".into()),
            _ => (name, value),
        })
        .collect()
}

#[tokio::test]
async fn both_versions_authorize_alike_and_share_the_file() {
    let world = world("alike").await;
    let started = world.original(true, None).await;
    let original_url = started["url"].as_str().unwrap().to_owned();
    let original_pending = world.file();
    let original_requests = world.log().await;
    std::fs::remove_dir_all(&world.dir).unwrap();

    world.configure(json!({})).await;
    let provider = world.provider(true);
    assert_eq!(
        provider.authorize(None, None, None).await.unwrap(),
        Outcome::Redirect
    );
    let url = provider.authorization_url().unwrap();
    assert_eq!(parameters(&url), parameters(&original_url));
    assert_eq!(shape(world.file()), shape(original_pending));
    let requests = world.log().await;
    let simple = |log: &[Value]| {
        log.iter()
            .map(|x| format!("{} {} {} {}", x["method"], x["path"], x["key"], x["body"]))
            .collect::<Vec<_>>()
    };
    assert_eq!(simple(&requests), simple(&original_requests));

    // The code of a flow Rust started, exchanged by 1.0.1.
    let code = world.code(&url).await;
    assert_eq!(
        world.original(true, Some(&code)).await["outcome"],
        "AUTHORIZED"
    );

    // Rust refreshes what 1.0.1 saved and 1.0.1 refreshes what Rust saved.
    let provider = world.provider(false);
    assert_eq!(
        provider.authorize(None, None, None).await.unwrap(),
        Outcome::Authorized
    );
    let by_rust = world.text();
    assert_eq!(world.original(false, None).await["outcome"], "AUTHORIZED");
    assert_eq!(shape(serde_json::from_str(&by_rust).unwrap()), {
        shape(world.file())
            .replace("access-3", "access-2")
            .replace("refresh-3", "refresh-2")
    });
    assert_eq!(provider.access_token().await.unwrap().expose(), "access-3");

    // The exchange of the code in Rust.
    let interactive = world.provider(true);
    world
        .configure(json!({ "tokenError": "invalid_grant" }))
        .await;
    assert!(interactive.authorize(None, None, None).await.is_ok());
    world.configure(json!({ "tokenError": null })).await;
    let code = world.code(&interactive.authorization_url().unwrap()).await;
    assert_eq!(
        interactive
            .authorize(Some(world.callback(&code)), None, None)
            .await
            .unwrap(),
        Outcome::Authorized
    );
    assert!(world.file().get("code_verifier").is_none() && world.file().get("state").is_none());
    assert_eq!(world.original(false, None).await["outcome"], "AUTHORIZED");
}

async fn authorized(world: &World) {
    let provider = world.provider(true);
    provider.authorize(None, None, None).await.unwrap();
    let code = world.code(&provider.authorization_url().unwrap()).await;
    provider
        .authorize(Some(world.callback(&code)), None, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn simultaneous_refreshes_keep_the_newest_token() {
    let world = world("race").await;
    authorized(&world).await;
    let mut file = world.file();
    file["mine"] = json!({ "kept": true });
    std::fs::write(world.dir.join("server-1.json"), file.to_string()).unwrap();
    world.configure(json!({ "delayMs": 300 })).await;

    let (first, second) = (world.provider(false), world.provider(false));
    // Both used the same access token before the refusal.
    first.access_token().await;
    second.access_token().await;
    let (a, b) = tokio::join!(
        first.authorize(None, None, None),
        second.authorize(None, None, None)
    );
    assert_eq!(
        (a.unwrap(), b.unwrap()),
        (Outcome::Authorized, Outcome::Authorized)
    );
    assert_eq!(world.file()["tokens"]["refresh_token"], "refresh-2");
    assert_eq!(world.file()["mine"]["kept"], true);
    let refreshes = world
        .log()
        .await
        .iter()
        .filter(|x| x["path"] == "/token")
        .count();
    assert_eq!(refreshes, 1);

    // Against 1.0.1, which does not take the lock: whoever loses, the account stays.
    let provider = world.provider(false);
    let (rust, _) = tokio::join!(
        provider.authorize(None, None, None),
        world.original(false, None)
    );
    assert_eq!(rust.ok(), Some(Outcome::Authorized));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(world.dir.join("server-1.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn refusals_drop_what_1_0_1_drops() {
    let world = world("refusals").await;
    for error in [
        json!("invalid_grant"),
        json!("invalid_client"),
        json!("unauthorized_client"),
        json!("invalid_scope"),
        json!(500),
    ] {
        let mut outcomes = Vec::new();
        for original in [true, false] {
            let _ = std::fs::remove_dir_all(&world.dir);
            world.configure(json!({ "tokenError": null })).await;
            authorized(&world).await;
            world.configure(json!({ "tokenError": error })).await;
            let failed = if original {
                world.original(false, None).await["outcome"] != "AUTHORIZED"
            } else {
                let outcome = world.provider(false).authorize(None, None, None).await;
                if let Err(problem) = &outcome {
                    assert!(!problem.to_string().contains("refresh-"), "{problem}");
                }
                outcome.is_err()
            };
            let left = std::fs::read(world.dir.join("server-1.json"))
                .ok()
                .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())
                .map(|record| record.get("tokens").is_some());
            outcomes.push((failed, left));
        }
        assert_eq!(outcomes[0], outcomes[1], "{error}");
    }
}

#[tokio::test]
async fn configured_headers_stay_on_the_server_origin() {
    let world = world("headers").await;
    for (mode, away) in [("same", false), ("port", true), ("host", true)] {
        let _ = std::fs::remove_dir_all(&world.dir);
        world
            .configure(json!({ "authServer": mode, "tokenError": null }))
            .await;
        authorized(&world).await;
        let log = world.log().await;
        let at_server =
            |x: &&Value| x["host"] == "127.0.0.1" && x["port"] == 0 && x["path"] != "/authorize";
        assert!(
            log.iter()
                .filter(at_server)
                .all(|x| x["key"] == "synthetic-key")
        );
        let elsewhere: Vec<_> = log.iter().filter(|x| !at_server(x)).collect();
        assert!(
            elsewhere.iter().all(|x| x["key"].is_null()),
            "{mode}: {elsewhere:?}"
        );
        let posted = log.iter().rfind(|x| x["path"] == "/token").unwrap();
        assert_eq!(posted["key"].is_null(), away, "{mode}");

        world
            .configure(json!({ "tokenError": "invalid_scope" }))
            .await;
        let refused = world
            .provider(false)
            .authorize(None, None, None)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(refused.contains("otro host"), away, "{mode}: {refused}");
        assert!(!refused.contains("synthetic-key"));
    }
}

#[tokio::test]
async fn token_and_registration_never_follow_to_another_origin() {
    let world = world("redirected").await;
    for status in [301, 302, 303, 307, 308] {
        let _ = std::fs::remove_dir_all(&world.dir);
        world
            .configure(json!({ "authServer": "redirect", "redirectStatus": status }))
            .await;
        let refused = world
            .provider(true)
            .authorize(None, None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("http://localhost:"), "{refused}");
        assert!(!refused.contains("hidden"), "{refused}");
        assert!(world.log().await.iter().all(|x| x["host"] == "127.0.0.1"));

        // With tokens already saved, the refresh token stays at the discovered server.
        world.configure(json!({ "authServer": "same" })).await;
        authorized(&world).await;
        let saved = world.file()["tokens"].clone();
        world.configure(json!({ "authServer": "redirect" })).await;
        let refused = world
            .provider(false)
            .authorize(None, None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("redirigió"), "{refused}");
        assert_eq!(world.file()["tokens"], saved);
        assert!(world.log().await.iter().all(|x| x["host"] == "127.0.0.1"));
    }
}

#[tokio::test]
async fn openid_discovery_and_client_secrets_match_the_sdk() {
    let world = world("methods").await;
    for (oidc, method) in [
        (true, "none"),
        (false, "client_secret_basic"),
        (false, "client_secret_post"),
        (true, "client_secret_basic"),
    ] {
        let mut runs = Vec::new();
        for original in [true, false] {
            let _ = std::fs::remove_dir_all(&world.dir);
            world
                .configure(json!({ "authServer": "same", "oidc": oidc, "methods": [method], "reset": true }))
                .await;
            if original {
                let started = world.original(true, None).await;
                let code = world.code(started["url"].as_str().unwrap()).await;
                assert_eq!(
                    world.original(true, Some(&code)).await["outcome"],
                    "AUTHORIZED"
                );
                assert_eq!(world.original(false, None).await["outcome"], "AUTHORIZED");
            } else {
                authorized(&world).await;
                let outcome = world.provider(false).authorize(None, None, None).await;
                assert_eq!(outcome.unwrap(), Outcome::Authorized);
            }
            let requests: Vec<_> = world
                .log()
                .await
                .iter()
                .filter(|x| x["path"] != "/authorize")
                .map(|x| {
                    let body = x["body"].as_str().unwrap();
                    let body = match body.split_once("&code_verifier=") {
                        Some((head, tail)) => {
                            let tail = tail.split_once('&').map_or("", |(_, rest)| rest);
                            format!("{head}&code_verifier=?&{tail}")
                        }
                        None => body.to_owned(),
                    };
                    format!(
                        "{} {} {} {body}",
                        x["method"], x["path"], x["authorization"]
                    )
                })
                .collect();
            runs.push((requests, shape(world.file())));
        }
        assert_eq!(runs[0], runs[1], "oidc={oidc} {method}");
    }
}

#[tokio::test]
async fn a_failing_authorization_server_never_costs_the_credentials() {
    let world = world("failing").await;
    authorized(&world).await;
    let saved = world.text();
    let impatient = || {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_millis(300))
            .build()
            .unwrap()
    };
    for config in [
        json!({ "tokenError": "html" }),
        json!({ "tokenError": "html502" }),
        json!({ "tokenError": null, "delayMs": 2000 }),
    ] {
        world.configure(config.clone()).await;
        let mut provider = world.options(false);
        provider.client = impatient();
        let outcome = Provider::new(provider)
            .unwrap()
            .authorize(None, None, None)
            .await;
        assert!(outcome.is_err(), "{config}");
        assert_eq!(world.text(), saved, "{config}");
    }
    let provider = world.options(false);
    let World {
        _server: server, ..
    } = &world;
    let pid = server.id().unwrap();
    assert!(
        std::process::Command::new("kill")
            .arg(pid.to_string())
            .status()
            .unwrap()
            .success()
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let outcome = Provider::new(provider)
        .unwrap()
        .authorize(None, None, None)
        .await;
    assert!(outcome.is_err(), "server down");
    assert_eq!(world.text(), saved);
}

const HELPER: &str = "HUB_MCP_OAUTH_HELPER";

/// The body of the processes the tests below start; nothing without the variable.
#[tokio::test]
async fn helper_process() {
    let Ok(job) = std::env::var(HELPER) else {
        return;
    };
    let job: Value = serde_json::from_str(&job).unwrap();
    let dir = PathBuf::from(job["dir"].as_str().unwrap());
    let server_url = job["serverUrl"].as_str().unwrap().to_owned();
    let store = OAuthStore::new(&dir);
    if job["work"] == "write" {
        // Bounded so that a failed parent never leaves it running.
        let started = std::time::Instant::now();
        for turn in 0..=i32::MAX {
            if started.elapsed() > std::time::Duration::from_secs(30) {
                return;
            }
            let name = if turn % 2 == 0 { "even" } else { "odd" };
            let secret = name.repeat(200_000);
            store
                .save_client_credentials("server-1", &server_url, name, Some(&secret))
                .await
                .unwrap();
        }
    }
    if job["work"] == "chaos" {
        chaos(&dir, &server_url, job["seed"].as_u64().unwrap()).await;
        return;
    }
    if job["work"] == "exchange" || job["work"] == "connect" {
        let provider = plain_provider(&dir, &server_url, true);
        let callback = job["code"].as_str().map(|code| Callback {
            code,
            state: job["state"].as_str().unwrap(),
        });
        let outcome = provider.authorize(callback, None, None).await;
        std::fs::write(
            dir.join("outcome"),
            outcome.map_or_else(|error| error.to_string(), |done| format!("{done:?}")),
        )
        .unwrap();
        return;
    }
    let provider = Provider::new(ProviderOptions {
        store,
        server_id: "server-1".into(),
        server_url,
        redirect_url: REDIRECT.into(),
        interactive: false,
        client: remote_client().unwrap(),
        headers: Vec::new(),
    })
    .unwrap();
    provider.access_token().await.unwrap();
    std::fs::write(dir.join(format!("ready-{}", std::process::id())), "").unwrap();
    let started = std::time::Instant::now();
    while !dir.join("go").exists() {
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(
        provider.authorize(None, None, None).await.unwrap(),
        Outcome::Authorized
    );
}

fn plain_provider(dir: &Path, server_url: &str, interactive: bool) -> Provider {
    Provider::new(ProviderOptions {
        store: OAuthStore::new(dir),
        server_id: "server-1".into(),
        server_url: server_url.to_owned(),
        redirect_url: REDIRECT.into(),
        interactive,
        client: remote_client().unwrap(),
        headers: Vec::new(),
    })
    .unwrap()
}

/// Connects, exchanges and refreshes in an order given by `seed`. Failures are expected: another
/// process moves the file and the server under it.
async fn chaos(dir: &Path, server_url: &str, seed: u64) {
    let mut random = seed;
    let mut pick = move |count: u64| {
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (random >> 33) % count
    };
    for _ in 0..25 {
        match pick(3) {
            0 => {
                let provider = plain_provider(dir, server_url, true);
                let _ = provider.authorize(None, None, None).await;
                let Some(url) = provider.authorization_url() else {
                    continue;
                };
                tokio::time::sleep(Duration::from_millis(pick(30))).await;
                let Ok(response) = remote_client().unwrap().get(url).send().await else {
                    continue;
                };
                let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
                let callback = Callback {
                    code: body["code"].as_str().unwrap_or_default(),
                    state: body["state"].as_str().unwrap_or_default(),
                };
                let _ = provider.authorize(Some(callback), None, None).await;
            }
            _ => {
                let provider = plain_provider(dir, server_url, false);
                let _ = provider.authorize(None, None, None).await;
            }
        }
    }
}

fn helper(world: &World, work: &str) -> std::process::Child {
    helper_with(world, json!({ "work": work }))
}

fn helper_with(world: &World, mut job: Value) -> std::process::Child {
    job["dir"] = json!(world.dir);
    job["serverUrl"] = json!(world.server_url());
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["helper_process", "--exact"])
        .env(HELPER, job.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn a_killed_writer_leaves_a_whole_file_and_no_lock() {
    let world = world("killed").await;
    let store = OAuthStore::new(&world.dir);
    let url = world.server_url();
    store
        .save_client_credentials("server-1", &url, "first", None)
        .await
        .unwrap();
    for round in 0..80_u64 {
        let before = world.text();
        let mut writer = helper(&world, "write");
        // Killed only once it is writing, at a varying point of its loop.
        while world.text() == before {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis((round * 7) % 40)).await;
        writer.kill().unwrap();
        writer.wait().unwrap();
        let information = world.file()["client_information"].clone();
        let name = information["client_id"].as_str().unwrap();
        if name != "first" {
            assert_eq!(
                information["client_secret"],
                name.repeat(200_000),
                "{round}"
            );
        }
    }
    let started = std::time::Instant::now();
    store
        .save_client_credentials("server-1", &url, "after", None)
        .await
        .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[tokio::test]
async fn two_processes_rotate_the_token_without_losing_it() {
    let world = world("processes").await;
    authorized(&world).await;
    world.configure(json!({ "delayMs": 20 })).await;
    let rounds = 40;
    for round in 0..rounds {
        let mut both = [helper(&world, "refresh"), helper(&world, "refresh")];
        let ready = |world: &World| {
            std::fs::read_dir(&world.dir)
                .unwrap()
                .filter(|x| {
                    x.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("ready-")
                })
                .map(|x| x.unwrap().path())
                .collect::<Vec<_>>()
        };
        while ready(&world).len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        std::fs::write(world.dir.join("go"), "").unwrap();
        for child in &mut both {
            assert!(child.wait().unwrap().success(), "round {round}");
        }
        for path in ready(&world) {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_file(world.dir.join("go")).unwrap();
    }
    let log = world.log().await;
    let refreshes = log.iter().filter(|x| x["path"] == "/token").count();
    assert_eq!(refreshes, rounds);
    assert_eq!(
        world.file()["tokens"]["refresh_token"],
        format!("refresh-{}", rounds + 1)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn only_old_temporary_files_of_the_server_are_removed() {
    let dir = std::env::temp_dir().join(format!("hub-mcp-oauth-{}-tmp", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("server-1.json.6.deadbeef.tmp")).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    let file = |name: &str, aged: bool| {
        let file = std::fs::File::create(dir.join(name)).unwrap();
        if aged {
            file.set_modified(old).unwrap();
        }
    };
    let gone = [
        "server-1.json.123.0a1b2c3d.tmp",
        "server-1.json.7.ffffffff.tmp",
    ];
    let kept = [
        "server-1.json.123.0a1b2c3d.tmp.bak",
        "server-1.json.124.0A1B2C3D.tmp",
        "server-1.json.123.0a1b2c3.tmp",
        "server-1.json.x.0a1b2c3d.tmp",
        "server-1.json..0a1b2c3d.tmp",
        "server-10.json.123.0a1b2c3d.tmp",
        "server-2.json.123.0a1b2c3d.tmp",
        "server-1.123.0a1b2c3d.tmp",
        "target",
    ];
    for name in gone.iter().chain(&kept) {
        file(name, true);
    }
    file("server-1.json.8.00000000.tmp", false);
    let link = dir.join("server-1.json.9.abcdef01.tmp");
    std::os::unix::fs::symlink(dir.join("target"), &link).unwrap();

    OAuthStore::new(&dir)
        .save_client_credentials("server-1", "http://127.0.0.1/mcp", "client", None)
        .await
        .unwrap();

    for name in gone {
        assert!(!dir.join(name).exists(), "{name}");
    }
    for name in kept {
        assert!(dir.join(name).exists(), "{name}");
    }
    assert!(dir.join("server-1.json.8.00000000.tmp").exists());
    assert!(dir.join("server-1.json.6.deadbeef.tmp").is_dir());
    assert!(link.symlink_metadata().unwrap().is_symlink());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// What another writer leaves while the refused request is still travelling.
async fn replaced_during(world: &World, code: Option<&str>, change: impl FnOnce(&mut Value)) {
    let provider = world.provider(code.is_some());
    let file = world.dir.join("server-1.json");
    let writer = async {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let mut record = world.file();
        change(&mut record);
        // As 1.0.1 does: no lock.
        std::fs::write(&file, record.to_string()).unwrap();
    };
    let callback = code.map(|code| world.callback(code));
    let _ = tokio::join!(provider.authorize(callback, None, None), writer);
}

#[tokio::test]
async fn tokens_never_land_on_what_another_writer_saved_meanwhile() {
    let world = world("kept").await;
    for replaced in ["client", "authorization"] {
        let _ = std::fs::remove_dir_all(&world.dir);
        world
            .configure(json!({ "tokenError": null, "delayMs": 0 }))
            .await;
        authorized(&world).await;
        let interactive = world.provider(true);
        std::fs::remove_file(world.dir.join("server-1.json")).unwrap();
        interactive.authorize(None, None, None).await.unwrap();
        let code = world.code(&interactive.authorization_url().unwrap()).await;
        world.configure(json!({ "delayMs": 400 })).await;
        replaced_during(&world, Some(&code), |record| {
            if replaced == "client" {
                record["client_information"]["client_id"] = "NEW".into();
            } else {
                record["state"] = "of-another".into();
                record["code_verifier"] = "of-another".into();
            }
        })
        .await;
        let record = world.file();
        if replaced == "client" {
            assert!(record.get("tokens").is_none(), "{record}");
        } else {
            assert!(record.get("tokens").is_some(), "{record}");
            assert_eq!(record["state"], "of-another");
            assert_eq!(record["code_verifier"], "of-another");
        }
    }
}

#[tokio::test]
async fn a_refusal_never_deletes_credentials_another_process_saved() {
    let world = world("replaced").await;
    for error in ["invalid_client", "unauthorized_client", "invalid_grant"] {
        let _ = std::fs::remove_dir_all(&world.dir);
        world
            .configure(json!({ "tokenError": null, "delayMs": 0 }))
            .await;
        authorized(&world).await;
        world
            .configure(json!({ "tokenError": error, "delayMs": 400 }))
            .await;
        replaced_during(&world, None, |record| {
            if error == "invalid_grant" {
                record["tokens"]["refresh_token"] = "of-another".into();
            } else {
                record["client_information"]["client_id"] = "NEW".into();
            }
        })
        .await;
        let record = world.file();
        assert!(record.get("tokens").is_some(), "{error}: {record}");
        assert!(record.get("client_information").is_some(), "{error}");

        // The exchange of a code, refused while another process saved tokens.
        world
            .configure(json!({ "tokenError": null, "delayMs": 0 }))
            .await;
        let interactive = world.provider(true);
        std::fs::remove_file(world.dir.join("server-1.json")).unwrap();
        interactive.authorize(None, None, None).await.unwrap();
        let code = world.code(&interactive.authorization_url().unwrap()).await;
        world
            .configure(json!({ "tokenError": "invalid_grant", "delayMs": 400 }))
            .await;
        replaced_during(&world, Some(&code), |record| {
            record["tokens"] =
                json!({ "access_token": "a", "token_type": "Bearer", "refresh_token": "r" });
        })
        .await;
        assert_eq!(world.file()["tokens"]["refresh_token"], "r");
    }
}

#[tokio::test]
async fn nothing_is_written_without_the_lock() {
    let world = world("busy").await;
    authorized(&world).await;
    let saved = world.text();
    let held = std::fs::File::create(world.dir.join("server-1.lock")).unwrap();
    held.lock().unwrap();
    let mut options = world.options(false);
    options.store =
        OAuthStore::new(&world.dir).with_lock_wait(std::time::Duration::from_millis(100));
    let refused = Provider::new(options)
        .unwrap()
        .authorize(None, None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("ocupado"), "{refused}");
    let store = OAuthStore::new(&world.dir).with_lock_wait(std::time::Duration::from_millis(100));
    assert!(store.delete("server-1").await.is_err());
    assert!(
        store
            .save_client_credentials("server-1", &world.server_url(), "x", None)
            .await
            .is_err()
    );
    assert_eq!(world.text(), saved);
}

#[tokio::test]
async fn a_refresh_token_stays_with_the_server_that_issued_it() {
    let world = world("issuer").await;
    authorized(&world).await;
    let issuer = world.origin.clone();
    assert_eq!(world.file()["tokens"]["issuer_origin"], issuer.as_str());

    // 1.0.1 reads the field, drops it on rewrite, and Rust takes it back on the next refresh.
    assert_eq!(world.original(false, None).await["outcome"], "AUTHORIZED");
    assert!(world.file()["tokens"].get("issuer_origin").is_none());
    let outcome = world.provider(false).authorize(None, None, None).await;
    assert_eq!(outcome.unwrap(), Outcome::Authorized);
    assert_eq!(world.file()["tokens"]["issuer_origin"], issuer.as_str());

    // The server now announces another authorization server.
    let saved = world.text();
    world.configure(json!({ "authServer": "host" })).await;
    let refused = world
        .provider(false)
        .authorize(None, None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains(&issuer), "{refused}");
    assert!(refused.contains("http://localhost:"), "{refused}");
    assert_eq!(world.text(), saved);
    assert!(world.log().await.iter().all(|x| x["path"] != "/token"));

    // Connecting the account again registers a new client there.
    let interactive = world.provider(true);
    assert_eq!(
        interactive.authorize(None, None, None).await.unwrap(),
        Outcome::Redirect
    );
    assert!(world.log().await.iter().any(|x| x["path"] == "/register"));
    assert!(world.file().get("tokens").is_none());
    let code = world.code(&interactive.authorization_url().unwrap()).await;
    interactive
        .authorize(Some(world.callback(&code)), None, None)
        .await
        .unwrap();
    let moved = world.file()["tokens"]["issuer_origin"].clone();
    assert!(moved.as_str().unwrap().starts_with("http://localhost:"));

    // A client the person typed is not replaced nor sent to the new server.
    world.configure(json!({ "authServer": "same" })).await;
    let mut record = world.file();
    record["client_information"] = json!({ "client_id": "typed", "client_secret": "typed-secret" });
    std::fs::write(world.dir.join("server-1.json"), record.to_string()).unwrap();
    let saved = world.text();
    let refused = world
        .provider(true)
        .authorize(None, None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("Volvé a cargar"), "{refused}");
    assert_eq!(world.text(), saved);
}

#[tokio::test]
async fn a_slow_server_never_holds_the_lock_past_the_deadline() {
    let world = world("slow").await;
    authorized(&world).await;
    let deadline = Duration::from_millis(500);
    let slow = |interactive: bool| {
        let mut options = world.options(interactive);
        options.store = OAuthStore::new(&world.dir).with_lock_wait(Duration::from_secs(3));
        Provider::new(options)
            .unwrap()
            .with_request_deadline(deadline)
    };
    for step in [
        "oauth-protected-resource",
        "oauth-authorization-server",
        "/register",
        "/token",
    ] {
        if step == "/register" {
            std::fs::remove_file(world.dir.join("server-1.json")).unwrap();
        }
        world.configure(json!({ "slow": step })).await;
        let (first, second) = (slow(true), slow(true));
        let started = Instant::now();
        let (first, second) = tokio::join!(
            first.authorize(None, None, None),
            second.authorize(None, None, None)
        );
        for outcome in [first, second] {
            let text = outcome.map_or_else(|error| error.to_string(), |_| String::new());
            assert!(!text.contains("ocupado"), "{step}: {text}");
        }
        assert!(started.elapsed() < Duration::from_secs(5), "{step}");
        let store = OAuthStore::new(&world.dir).with_lock_wait(Duration::from_millis(50));
        store.delete("other-server").await.unwrap();
        world.configure(json!({ "slow": null })).await;
        if step == "/register" {
            authorized(&world).await;
        }
    }
}

/// Runs `job` in another process while this one holds the lock, applies `change` once that process
/// has discovered the server and waits, and returns what it answered.
async fn while_waiting(world: &World, job: Value, change: impl FnOnce(&mut Value)) -> String {
    let held = std::fs::File::create(world.dir.join("server-1.lock")).unwrap();
    held.lock().unwrap();
    world.configure(json!({})).await;
    let _ = std::fs::remove_file(world.dir.join("outcome"));
    let mut other = helper_with(world, job);
    let started = Instant::now();
    while !world
        .log()
        .await
        .iter()
        .any(|x| x["path"] == "/.well-known/oauth-authorization-server")
    {
        assert!(started.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut record = world.file();
    change(&mut record);
    std::fs::write(world.dir.join("server-1.json"), record.to_string()).unwrap();
    drop(held);
    assert!(other.wait().unwrap().success());
    std::fs::read_to_string(world.dir.join("outcome")).unwrap()
}

fn token_bodies(log: &[Value]) -> Vec<String> {
    log.iter()
        .filter(|x| x["path"] == "/token")
        .map(|x| x["body"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_request_is_built_from_what_the_lock_holder_reads() {
    let world = world("waiting").await;
    authorized(&world).await;

    // The client changes while the refresh waits: it travels with its own tokens.
    while_waiting(&world, json!({ "work": "connect" }), |record| {
        record["client_information"]["client_id"] = "NEW".into();
    })
    .await;
    let bodies = token_bodies(&world.log().await);
    assert!(
        bodies.iter().all(|x| x.contains("client_id=NEW")),
        "{bodies:?}"
    );
    assert_eq!(world.file()["client_information"]["client_id"], "NEW");

    // Another process resolves a change of server while this one waits to do it.
    world.configure(json!({ "authServer": "host" })).await;
    while_waiting(&world, json!({ "work": "connect" }), |record| {
        record["client_information"] = json!({ "client_id": "theirs", "redirect_uris": [] });
        record.as_object_mut().unwrap().remove("tokens");
    })
    .await;
    assert_eq!(world.file()["client_information"]["client_id"], "theirs");
    assert!(world.log().await.iter().all(|x| x["path"] != "/register"));
}

#[tokio::test]
async fn a_code_is_only_sent_where_its_authorization_started() {
    let world = world("pending").await;
    let interactive = world.provider(true);
    interactive.authorize(None, None, None).await.unwrap();
    let code = world.code(&interactive.authorization_url().unwrap()).await;
    let state = world.file()["state"].clone();
    world.configure(json!({ "authServer": "host" })).await;
    let job = json!({ "work": "exchange", "code": code, "state": state });
    let mut other = helper_with(&world, job);
    assert!(other.wait().unwrap().success());
    let outcome = std::fs::read_to_string(world.dir.join("outcome")).unwrap();
    assert!(outcome.contains("empezó en"), "{outcome}");
    assert!(token_bodies(&world.log().await).is_empty());

    // Another authorization replaced the pending one: the old code stays here.
    world.configure(json!({ "authServer": "same" })).await;
    let stale = Callback {
        code: &code,
        state: "of-an-older-one",
    };
    assert!(
        interactive
            .authorize(Some(stale), None, None)
            .await
            .is_err()
    );
    assert!(token_bodies(&world.log().await).is_empty());
}

#[tokio::test]
async fn an_authorization_started_by_1_0_1_can_be_finished() {
    let world = world("legacy-pending").await;
    let started = world.original(true, None).await;
    let url = started["url"].as_str().unwrap();
    let code = world.code(url).await;
    let finished = world.provider(true);
    let outcome = finished
        .authorize(Some(world.callback(&code)), None, None)
        .await;
    assert_eq!(outcome.unwrap(), Outcome::Authorized);
}

#[tokio::test]
async fn processes_moving_between_servers_never_cross_their_secrets() {
    let world = world("chaos").await;
    world
        .configure(json!({ "tagged": true, "methods": ["client_secret_post"], "delayMs": 5 }))
        .await;
    for round in 0..3_u64 {
        let workers: Vec<_> = (0..5)
            .map(|worker| {
                helper_with(
                    &world,
                    json!({ "work": "chaos", "seed": round * 5 + worker + 1 }),
                )
            })
            .collect();
        let flips = async {
            for flip in 0..12 {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let server = if flip % 2 == 0 { "host" } else { "same" };
                world.configure(json!({ "authServer": server })).await;
            }
        };
        flips.await;
        for mut worker in workers {
            assert!(worker.wait().unwrap().success());
        }
    }
    let violations = world.violations().await;
    assert!(violations.is_empty(), "{violations:?}");

    // The last state is one that still works.
    world.configure(json!({ "authServer": "same" })).await;
    let connect = world.provider(true);
    if connect.authorize(None, None, None).await.unwrap() == Outcome::Redirect {
        let url = connect.authorization_url().unwrap();
        let code = world.code(&url).await;
        connect
            .authorize(Some(world.callback(&code)), None, None)
            .await
            .unwrap();
    }
    let outcome = world.provider(false).authorize(None, None, None).await;
    assert_eq!(outcome.unwrap(), Outcome::Authorized);
    let record = world.file();
    assert_eq!(
        record["client_information"]["issuer_origin"],
        record["tokens"]["issuer_origin"]
    );
}
