#![allow(clippy::unwrap_used)]

//! Differential against 1.0.1 over synthetic servers and credentials. Needs `node`, the SDK and
//! `packages/gateway/dist`.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use hub_contracts::Secret;
use hub_mcp::http::AuthProvider as _;
use hub_mcp::network::remote_client;
use hub_mcp::oauth::{OAuthStore, Outcome, Provider, ProviderOptions};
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
        Provider::new(ProviderOptions {
            store: OAuthStore::new(&self.dir),
            server_id: "server-1".into(),
            server_url: self.server_url(),
            redirect_url: REDIRECT.into(),
            interactive,
            client: remote_client().unwrap(),
            headers: vec![("x-key".into(), Secret::new("synthetic-key"))],
        })
        .unwrap()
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
            .authorize(Some(&code), None, None)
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
    provider.authorize(Some(&code), None, None).await.unwrap();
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
    for (mode, away) in [
        ("same", false),
        ("port", true),
        ("host", true),
        ("redirect", true),
    ] {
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
