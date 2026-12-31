//! The check, the download, the installation, the background schedule and the hints of the
//! updater against the modules of 1.0.3, over a server of the test on loopback.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{Scratch, repository};
use ed25519_dalek::{Signer as _, SigningKey};
use hub_desktop::command::{Failed, Runner, Spawner};
use hub_desktop::update::contract::{Artifact, TrustSet};
use hub_desktop::update::feed::{
    Download, Feed, download_asset, is_loopback_url, is_trusted_download, resolve_feed,
};
use hub_desktop::update::hint::{Answer, Hints, UpdateHintListener};
use hub_desktop::update::report::{OverrideCheck, UpdateReason, override_is_safe, postponed_line};
use hub_desktop::update::silent::{
    Applied, SilentUpdates, Updates, hidden_update_launch, update_relaunch_args,
};
use hub_desktop::update::text::{Language, Message};
use hub_desktop::update::trust::parse_trust_set;
use hub_desktop::update::updater::{
    Advance, AutoUpdater, Bridges, Downloaded, Gate, Options, Outcome, Platform, Prepared, Status,
    Strategy, TrustProvider, asset_name, bundle_of, detect_strategy,
};
use hub_desktop::{BoxFuture, Error};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

fn reference(input: &Value) -> Value {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/updater-reference.mjs");
    let mut child = Command::new("node")
        .arg(fixture)
        .env("REPOSITORY", repository())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.to_string().as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "the reference failed");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// How the server answers one request.
#[derive(Clone, Default)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Bytes of the body sent before closing, or before going silent.
    send: Option<usize>,
    silent: bool,
    /// Answers a `Range` with the rest of the body from there.
    ranged: bool,
}

fn ok(body: impl Into<Vec<u8>>) -> Reply {
    Reply {
        status: 200,
        body: body.into(),
        ..Reply::default()
    }
}

fn status(status: u16) -> Reply {
    Reply {
        status,
        ..Reply::default()
    }
}

fn moved(to: &str) -> Reply {
    Reply {
        status: 302,
        headers: vec![("Location".to_owned(), to.to_owned())],
        ..Reply::default()
    }
}

#[derive(Default)]
struct Served {
    /// The replies of each path, in turn; the last one repeats.
    routes: HashMap<String, Vec<Reply>>,
    asked: HashMap<String, usize>,
    log: Vec<String>,
}

struct Server {
    base: String,
    served: Arc<Mutex<Served>>,
}

fn answer(mut stream: TcpStream, served: &Mutex<Served>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let path = first.split(' ').nth(1).unwrap_or("").to_owned();
    let mut range = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if line.to_ascii_lowercase().starts_with("range:") {
            range = line[6..].trim().to_owned();
        }
    }
    let mut reply = {
        let mut served = served.lock().unwrap();
        // Where a transfer is taken up again depends on what each side had written.
        let resumed = if range.is_empty() { "" } else { "resumed" };
        served.log.push(format!("{path} {resumed}"));
        let at = served.asked.entry(path.clone()).or_default();
        let index = *at;
        *at += 1;
        let replies = served.routes.get(&path);
        replies
            .and_then(|replies| replies.get(index).or_else(|| replies.last()))
            .cloned()
            .unwrap_or_else(|| status(404))
    };
    let from = range
        .strip_prefix("bytes=")
        .and_then(|from| from.strip_suffix('-'))
        .and_then(|from| from.parse::<usize>().ok());
    if let Some(from) = from.filter(|from| reply.ranged && *from < reply.body.len()) {
        let whole = reply.body.len();
        reply.status = 206;
        reply.headers.push((
            "Content-Range".to_owned(),
            format!("bytes {from}-{}/{whole}", whole - 1),
        ));
        reply.body.drain(..from);
    }
    let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", reply.status);
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", reply.body.len()));
    let sent = reply.send.unwrap_or(reply.body.len()).min(reply.body.len());
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&reply.body[..sent]);
    let _ = stream.flush();
    if sent < reply.body.len() {
        // What was sent reaches the disk of the other side before the cut.
        std::thread::sleep(Duration::from_millis(200));
    }
    if reply.silent {
        std::thread::sleep(Duration::from_secs(3));
    }
}

impl Server {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::new(Mutex::new(Served::default()));
        let shared = served.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let served = shared.clone();
                std::thread::spawn(move || answer(stream, &served));
            }
        });
        Self { base, served }
    }

    /// The requests made since the last call, and the replies start over.
    fn taken(&self) -> Vec<String> {
        let mut served = self.served.lock().unwrap();
        served.asked.clear();
        std::mem::take(&mut served.log)
    }
}

fn key(seed: u8) -> (SigningKey, String) {
    let signing = SigningKey::from_bytes(&[seed; 32]);
    let mut spki = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    spki.extend_from_slice(signing.verifying_key().as_bytes());
    (signing, STANDARD.encode(spki))
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone)]
struct Scenario {
    name: &'static str,
    language: &'static str,
    /// Of the running version.
    current: &'static str,
    platform: &'static str,
    enabled: bool,
    no_auto_update: bool,
    min_bytes: u64,
    timeout_ms: u64,
    idle_ms: u64,
    routes: Vec<(String, Vec<Reply>)>,
    /// The keys and whether the signature is required.
    trust: Option<(Value, bool)>,
    /// Enabled, allows the version, allows the artifact.
    gate: Option<(bool, bool, bool)>,
    /// The folder of the installation does not let the person write.
    read_only: bool,
    tools: Value,
    steps: Vec<&'static str>,
}

const NEW: &str = "2.0.0";
/// Above the largest pid of macOS and of the default of Linux.
const GONE: u32 = 4_194_305;

fn content() -> Vec<u8> {
    (0..300_000_u32).map(|at| (at % 251) as u8).collect()
}

/// A release with these assets: name, size and digest as they are published.
fn published(base: &str, prefix: &str, assets: &[(&str, Value, Value)]) -> Reply {
    let assets: Vec<Value> = assets
        .iter()
        .map(|(name, size, digest)| {
            json!({ "name": name, "size": size, "digest": digest,
                "browser_download_url": format!("{base}/{prefix}/dl/{name}") })
        })
        .collect();
    ok(
        json!({ "tag_name": "v2.0.0", "body": " notas ", "html_url": "https://example.test/r",
        "assets": assets })
        .to_string(),
    )
}

fn scenarios(base: &str) -> Vec<Scenario> {
    let body = content();
    let size = json!(body.len());
    let digest = json!(format!("sha256:{}", sha(&body)));
    let image = "AgentHub-arm64.AppImage";
    let dmg = "AgentHub-arm64.dmg";
    let exe = "AgentHub-Setup-arm64.exe";
    let tools = json!({ "helperArchs": "arm64", "archs": "x86_64 arm64", "listing": "Applications\nAgent Hub.app\n",
        "info": { "CFBundleIdentifier": "io.craftech.agenthub", "CFBundleShortVersionString": NEW,
            "CFBundleExecutable": "Agent Hub" }, "fail": null, "pids": "[11,12]" });
    let plain = |name: &'static str| Scenario {
        name,
        language: "es",
        current: "1.0.3",
        platform: "linux",
        enabled: true,
        no_auto_update: false,
        min_bytes: 1000,
        timeout_ms: 10_000,
        idle_ms: 10_000,
        routes: Vec::new(),
        trust: None,
        gate: None,
        read_only: false,
        tools: tools.clone(),
        steps: vec!["check"],
    };
    let latest = |name: &str, reply: Reply| {
        (
            format!("/{name}/repos/aguara-guazu/agent-hub/releases/latest"),
            vec![reply],
        )
    };
    let dl =
        |name: &str, asset: &str, replies: Vec<Reply>| (format!("/{name}/dl/{asset}"), replies);
    // A release of one asset, with what the server gives when it is downloaded.
    let offered =
        |name: &'static str, asset: &str, size: Value, digest: Value, replies: Vec<Reply>| {
            let mut scenario = plain(name);
            scenario.routes = vec![
                latest(name, published(base, name, &[(asset, size, digest)])),
                dl(name, asset, replies),
            ];
            scenario
        };
    let good = |name: &'static str| {
        offered(
            name,
            image,
            size.clone(),
            digest.clone(),
            vec![ok(body.clone())],
        )
    };
    let cut = |sent: usize| Reply {
        send: Some(sent),
        ..ok(body.clone())
    };
    let rest = || Reply {
        ranged: true,
        ..ok(body.clone())
    };
    let wrong_range = Reply {
        status: 206,
        headers: vec![(
            "Content-Range".to_owned(),
            "bytes 5-299999/300000".to_owned(),
        )],
        body: body[5..].to_vec(),
        ..Reply::default()
    };
    let single = |name: &'static str, reply: Reply| {
        let mut scenario = plain(name);
        scenario.routes = vec![latest(name, reply)];
        scenario
    };

    let mut all = vec![
        single("none", status(404)),
        single("broken-api", status(500)),
        single("not-json", ok("{")),
        single("bad-tag", ok(r#"{"tag_name":"v2"}"#)),
        single("no-tag", ok("{}")),
        single("older", ok(r#"{"tag_name":"v1.0.3","assets":[]}"#)),
        single("no-asset", ok(r#"{"tag_name":"v2.0.0"}"#)),
        single(
            "api-away",
            moved(&format!("{}/x", base.replace("127.0.0.1", "localhost"))),
        ),
        offered(
            "no-digest",
            image,
            size.clone(),
            Value::Null,
            vec![ok(body.clone())],
        ),
        offered(
            "no-size",
            image,
            Value::Null,
            digest.clone(),
            vec![ok(body.clone())],
        ),
        good("downloads"),
        offered(
            "other-hash",
            image,
            size.clone(),
            json!(format!("SHA256:{}", "0".repeat(64))),
            vec![ok(body.clone())],
        ),
        offered(
            "other-size",
            image,
            json!(body.len() + 1),
            digest.clone(),
            vec![ok(body.clone())],
        ),
        offered(
            "forbidden",
            image,
            size.clone(),
            digest.clone(),
            vec![status(403)],
        ),
        offered(
            "resumed",
            image,
            size.clone(),
            digest.clone(),
            vec![cut(100_000), rest()],
        ),
        offered(
            "resumed-twice",
            image,
            size.clone(),
            digest.clone(),
            vec![
                cut(100_000),
                Reply {
                    send: Some(50_000),
                    ..rest()
                },
                rest(),
            ],
        ),
        offered(
            "cut-thrice",
            image,
            size.clone(),
            digest.clone(),
            vec![
                cut(100_000),
                Reply {
                    send: Some(1_000),
                    ..rest()
                },
                Reply {
                    send: Some(1_000),
                    ..rest()
                },
            ],
        ),
        offered(
            "range-ignored",
            image,
            size.clone(),
            digest.clone(),
            vec![cut(100_000), ok(body.clone())],
        ),
        offered(
            "range-wrong",
            image,
            size.clone(),
            digest.clone(),
            vec![cut(100_000), wrong_range.clone()],
        ),
        offered(
            "moved",
            image,
            size.clone(),
            digest.clone(),
            vec![moved("there"), ok(body.clone())],
        ),
        offered(
            "moved-away",
            image,
            size.clone(),
            digest.clone(),
            vec![moved("https://example.test/x")],
        ),
        offered(
            "moved-nowhere",
            image,
            size.clone(),
            digest.clone(),
            vec![status(302)],
        ),
        offered(
            "moved-forever",
            image,
            size.clone(),
            digest.clone(),
            vec![moved(image)],
        ),
    ];
    let mut stalled = offered(
        "stalled",
        image,
        size.clone(),
        digest.clone(),
        vec![
            Reply {
                silent: true,
                ..cut(100_000)
            },
            Reply {
                silent: true,
                send: Some(0),
                ..rest()
            },
        ],
    );
    stalled.idle_ms = 300;
    let mut slow = offered(
        "timed-out",
        image,
        size.clone(),
        digest.clone(),
        vec![Reply {
            silent: true,
            ..cut(100_000)
        }],
    );
    slow.timeout_ms = 600;
    let mut small = good("too-small");
    small.min_bytes = 1_000_000;
    let mut blocked_version = good("blocked-version");
    blocked_version.gate = Some((true, false, true));
    let mut blocked_artifact = good("blocked-artifact");
    blocked_artifact.gate = Some((true, true, false));
    let mut switched_off = good("switched-off");
    switched_off.gate = Some((false, true, true));
    let mut not_packaged = good("not-packaged");
    not_packaged.enabled = false;
    let mut opted_out = good("opted-out");
    opted_out.no_auto_update = true;
    let mut notified = good("deb");
    notified.platform = "other";
    let mut strange = good("strange-current");
    strange.current = "1.0";
    let mut english = offered(
        "english",
        image,
        size.clone(),
        digest.clone(),
        vec![status(403)],
    );
    english.language = "en";
    all.extend([
        stalled,
        slow,
        small,
        blocked_version,
        blocked_artifact,
        switched_off,
        not_packaged,
        opted_out,
        notified,
        strange,
        english,
    ]);

    // The signed manifest.
    let (signing, spki) = key(1);
    let (_, next) = key(2);
    let manifest = |version: &str, name: &str, size: usize, digest: &str| {
        format!(
            r#"{{"assets":[{{"name":"{name}","sha256":"{digest}","size":{size}}}],"next_trust":{{"keys":[{{"ed25519_spki_b64":"{next}","id":"k2"}}],"revoked":[]}},"schema":1,"version":"{version}"}}"#
        )
    };
    let signature = |raw: &str| {
        let signature = STANDARD.encode(signing.sign(raw.as_bytes()).to_bytes());
        json!({ "key_id": "k1", "sig_b64": signature }).to_string()
    };
    let trusted = json!({ "keys": [{ "id": "k1", "ed25519_spki_b64": spki }], "revoked": [] });
    let empty = json!({ "keys": [], "revoked": [] });
    let signed = |name: &'static str,
                  raw: String,
                  signature: Option<String>,
                  trust: &Value,
                  require: bool,
                  published_digest: Value| {
        let mut assets = vec![
            (image, size.clone(), published_digest),
            ("AgentHub-update.json", json!(raw.len()), Value::Null),
        ];
        if signature.is_some() {
            assets.push(("AgentHub-update.json.sig", json!(1), Value::Null));
        }
        let mut scenario = plain(name);
        scenario.routes = vec![
            latest(name, published(base, name, &assets)),
            dl(name, image, vec![ok(body.clone())]),
            dl(name, "AgentHub-update.json", vec![ok(raw)]),
            dl(
                name,
                "AgentHub-update.json.sig",
                vec![ok(signature.unwrap_or_default())],
            ),
        ];
        scenario.trust = Some((trust.clone(), require));
        scenario
    };
    let raw = manifest(NEW, image, body.len(), &sha(&body));
    let sig = Some(signature(&raw));
    let other_version = manifest("2.0.1", image, body.len(), &sha(&body));
    let other_asset = manifest(NEW, "other", body.len(), &sha(&body));
    let other_digest = manifest(NEW, image, body.len(), &"1".repeat(64));
    let other_length = manifest(NEW, image, body.len() + 1, &sha(&body));
    // Canonical and well signed: only its size refuses it.
    let entry = |at: u32| {
        format!(
            r#"{{"name":"other-{at}","sha256":"{}","size":1}}"#,
            "2".repeat(64)
        )
    };
    let huge = raw.replacen(
        r#""assets":["#,
        &format!(
            r#""assets":[{},"#,
            (0..3000).map(entry).collect::<Vec<_>>().join(",")
        ),
        1,
    );
    all.extend([
        signed(
            "signed",
            raw.clone(),
            sig.clone(),
            &trusted,
            false,
            digest.clone(),
        ),
        signed(
            "signed-required",
            raw.clone(),
            sig.clone(),
            &trusted,
            true,
            Value::Null,
        ),
        signed(
            "unsigned-required",
            raw.clone(),
            None,
            &trusted,
            false,
            digest.clone(),
        ),
        signed(
            "wrong-signature",
            raw.clone(),
            Some(signature("x")),
            &trusted,
            false,
            digest.clone(),
        ),
        signed(
            "manifest-version",
            other_version.clone(),
            Some(signature(&other_version)),
            &trusted,
            false,
            digest.clone(),
        ),
        signed(
            "manifest-asset",
            other_asset.clone(),
            Some(signature(&other_asset)),
            &trusted,
            false,
            digest.clone(),
        ),
        signed(
            "manifest-digest",
            other_digest.clone(),
            Some(signature(&other_digest)),
            &trusted,
            false,
            digest.clone(),
        ),
        signed(
            "manifest-size",
            other_length.clone(),
            Some(signature(&other_length)),
            &trusted,
            false,
            digest.clone(),
        ),
        signed(
            "manifest-integrity",
            raw.clone(),
            None,
            &empty,
            false,
            Value::Null,
        ),
        signed(
            "manifest-huge",
            huge.clone(),
            Some(signature(&huge)),
            &trusted,
            false,
            digest.clone(),
        ),
    ]);
    let mut missing = good("manifest-missing");
    missing.trust = Some((trusted.clone(), false));
    all.push(missing);

    // The bundle of macOS.
    let mac = |name: &'static str, change: &dyn Fn(&mut Value)| {
        let mut scenario = offered(
            name,
            dmg,
            size.clone(),
            digest.clone(),
            vec![ok(body.clone())],
        );
        scenario.platform = "darwin";
        scenario.steps = vec!["check", "prepare", "prepare", "apply", "cleanup"];
        change(&mut scenario.tools);
        scenario
    };
    all.extend([
        mac("dmg", &|_| {}),
        mac("dmg-identifier", &|tools| {
            tools["info"]["CFBundleIdentifier"] = json!("other")
        }),
        mac("dmg-version", &|tools| {
            tools["info"]["CFBundleShortVersionString"] = json!("2.0.1")
        }),
        mac("dmg-executable", &|tools| {
            tools["info"]["CFBundleExecutable"] = json!("a/b")
        }),
        mac("dmg-signature", &|tools| {
            tools["fail"] = json!("bundle-codesign")
        }),
        mac("dmg-architecture", &|tools| {
            tools["archs"] = json!("x86_64")
        }),
        mac("dmg-empty", &|tools| {
            tools["listing"] = json!("Applications\n")
        }),
        mac("dmg-copy", &|tools| tools["fail"] = json!("ditto")),
        mac("dmg-mount", &|tools| tools["fail"] = json!("hdiutil")),
        mac("helper-arch", &|tools| {
            tools["helperArchs"] = json!("x86_64")
        }),
        mac("helper-signature", &|tools| {
            tools["fail"] = json!("helper-codesign")
        }),
    ]);

    // Windows and the AppImage.
    let mut nsis = offered(
        "nsis",
        exe,
        size.clone(),
        digest.clone(),
        vec![ok(body.clone())],
    );
    nsis.platform = "win32";
    nsis.steps = vec!["bridges", "check", "apply", "cleanup"];
    let mut unlisted = nsis.clone();
    unlisted.name = "nsis-unlisted";
    unlisted.routes = vec![latest("nsis-unlisted", status(404))];
    unlisted.tools["fail"] = json!("powershell");
    unlisted.steps = vec!["bridges"];
    let mut appimage = good("appimage");
    appimage.steps = vec!["bridges", "check", "apply", "cleanup"];
    let bridges = |name: &'static str, pids: String, steps: Vec<&'static str>| {
        let mut scenario = nsis.clone();
        scenario.name = name;
        scenario.tools["pids"] = json!(pids);
        scenario.steps = steps;
        scenario
    };
    let alive = format!("[{}]", std::process::id());
    all.extend([
        bridges(
            "bridges-gone",
            format!("[{GONE}]"),
            vec!["bridges", "bridges"],
        ),
        bridges("bridges-alive", alive.clone(), vec!["bridges", "bridges"]),
        bridges("bridges-later", alive, vec!["bridges", "later", "bridges"]),
    ]);
    let mut tampered = mac("dmg-tampered", &|_| {});
    tampered.steps = vec!["check", "tamper", "prepare"];
    // Without the cleanup, which would hide a download left after the stage.
    let mut kept = mac("dmg-staged", &|_| {});
    kept.steps = vec!["check", "prepare"];
    all.push(kept);
    let mut locked = mac("dmg-locked", &|_| {});
    locked.read_only = true;
    locked.steps = vec!["check"];
    let mut locked_image = good("appimage-locked");
    locked_image.read_only = true;
    let other_total = Reply {
        status: 206,
        headers: vec![(
            "Content-Range".to_owned(),
            "bytes 100000-299999/300001".to_owned(),
        )],
        body: body[100_000..].to_vec(),
        ..Reply::default()
    };
    all.extend([
        tampered,
        locked,
        locked_image,
        offered(
            "range-total",
            image,
            size.clone(),
            digest.clone(),
            vec![cut(100_000), other_total],
        ),
    ]);
    all.extend([nsis, unlisted, appimage]);
    all
}

/// The folders of one side of a scenario.
struct Side {
    root: Scratch,
    executable: String,
    appimage: PathBuf,
    helper: PathBuf,
    temporary: PathBuf,
}

impl Side {
    fn new(platform: &str) -> Self {
        let root = Scratch::new();
        let folder = root.0.join("apps");
        let temporary = root.0.join("tmp");
        let macos = folder.join("Agent Hub.app/Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&temporary).unwrap();
        fs::create_dir_all(temporary.join("agenthub-update-old")).unwrap();
        fs::write(temporary.join("not-mine"), "").unwrap();
        fs::write(folder.join("Uninstall Agent Hub.exe"), "").unwrap();
        let appimage = folder.join("Agent Hub.AppImage");
        fs::write(&appimage, "old").unwrap();
        let helper = root.0.join("agenthub-swap");
        fs::write(&helper, "").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        let executable = if platform == "darwin" {
            macos.join("Agent Hub")
        } else {
            folder.join("Agent Hub.exe")
        };
        Self {
            executable: executable.to_str().unwrap().to_owned(),
            appimage,
            helper,
            temporary,
            root,
        }
    }

    fn lock(&self, read_only: bool) {
        let mode = if read_only { 0o555 } else { 0o755 };
        fs::set_permissions(self.root.0.join("apps"), fs::Permissions::from_mode(mode)).unwrap();
    }

    /// What is left on disk, with the mode of each entry.
    fn tree(&self) -> Value {
        fn walk(folder: &Path, found: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                }
                found.push(path);
            }
        }
        let mut found = Vec::new();
        walk(&self.root.0, &mut found);
        let mut lines: Vec<Value> = found
            .iter()
            .map(|path| {
                let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
                json!(format!("{mode:o} {}", path.to_str().unwrap()))
            })
            .map(|mut line| {
                self.steady(&mut line);
                line
            })
            .collect();
        lines.sort_by_key(Value::to_string);
        json!(lines)
    }

    /// What depends on the side or on chance, replaced.
    fn steady(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                *text = text.replace(self.root.0.to_str().unwrap(), "<side>");
                for prefix in ["agenthub-update-", "agenthub-mount-"] {
                    let mut from = 0;
                    while let Some(found) = text[from..].find(prefix) {
                        let start = from + found + prefix.len();
                        let end = text[start..]
                            .find('/')
                            .map_or(text.len(), |end| start + end);
                        if &text[start..end] != "old" {
                            text.replace_range(start..end, "*");
                        }
                        from = start;
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.steady(item)),
            Value::Object(entries) => entries.values_mut().for_each(|item| self.steady(item)),
            _ => {}
        }
    }
}

struct Tools {
    script: Value,
    helper: String,
    calls: Mutex<Vec<Vec<String>>>,
    spawned: Mutex<Vec<Vec<String>>>,
}

impl Runner for Tools {
    fn run<'a>(
        &'a self,
        command: &'a str,
        args: Vec<OsString>,
    ) -> BoxFuture<'a, Result<String, Failed>> {
        Box::pin(async move {
            let args: Vec<String> = args
                .iter()
                .map(|a| a.to_str().unwrap().to_owned())
                .collect();
            let mut call = vec![command.to_owned()];
            call.extend(args.iter().cloned());
            self.calls.lock().unwrap().push(call);
            let name = command.rsplit(['/', '\\']).next().unwrap();
            let script = &self.script;
            let fail = |tool: &str| {
                if script["fail"] == tool {
                    Err(Failed {
                        message: format!("Command failed: {tool}"),
                        ..Failed::default()
                    })
                } else {
                    Ok(())
                }
            };
            let text = |key: &str| script[key].as_str().unwrap().to_owned();
            Ok(match name {
                "lipo" if args[1] == self.helper => format!("{}\n", text("helperArchs")),
                "lipo" => format!("{}\n", text("archs")),
                "codesign" => {
                    let deep = args.iter().any(|arg| arg == "--deep");
                    fail(if deep {
                        "bundle-codesign"
                    } else {
                        "helper-codesign"
                    })?;
                    String::new()
                }
                "ls" => text("listing"),
                "ditto" => {
                    fs::create_dir_all(Path::new(&args[1]).join("Contents/MacOS")).unwrap();
                    fail("ditto")?;
                    String::new()
                }
                "plutil" => script["info"].to_string(),
                "rm" => {
                    let _ = fs::remove_dir_all(&args[1]);
                    String::new()
                }
                name if name.starts_with("powershell") => {
                    fail("powershell")?;
                    text("pids")
                }
                other => {
                    fail(other)?;
                    String::new()
                }
            })
        })
    }
}

impl Spawner for Tools {
    fn spawn(&self, command: &Path, args: &[&str]) -> Result<(), String> {
        let mut call = vec![command.to_str().unwrap().to_owned()];
        call.extend(args.iter().map(|arg| (*arg).to_owned()));
        self.spawned.lock().unwrap().push(call);
        Ok(())
    }
}

struct Trust(TrustSet, bool);

impl TrustProvider for Trust {
    fn current(&self) -> Result<TrustSet, Error> {
        Ok(self.0.clone())
    }
    fn require_signature(&self) -> Result<bool, Error> {
        Ok(self.1)
    }
}

struct Fixed(bool, bool, bool);

impl Gate for Fixed {
    fn is_enabled(&self) -> Result<bool, Error> {
        Ok(self.0)
    }
    fn allows(&self, _: &str, _: &str, artifact: Artifact<'_>) -> Result<bool, Error> {
        Ok(match artifact {
            Artifact::Unresolved => self.1,
            _ => self.2,
        })
    }
}

fn downloaded(update: &Downloaded) -> Value {
    let mut found = json!({ "state": "downloaded", "version": update.version,
        "path": update.path, "strategy": update.strategy.name(), "sha256": update.sha256,
        "size": update.size, "trust": update.trust.name() });
    if let Some(next) = &update.next_trust {
        found["nextTrust"] = next.to_js().to_serde();
    }
    if let Some(stage) = &update.stage {
        found["stage"] = json!({ "id": stage.id, "path": stage.path });
    }
    found
}

fn status_of(status: &Status) -> Value {
    match status {
        Status::Disabled => json!({ "state": "disabled" }),
        Status::UpToDate { version } => json!({ "state": "up-to-date", "version": version }),
        Status::Available { version, page } => {
            json!({ "state": "available", "version": version, "page": page })
        }
        Status::Downloaded(update) => downloaded(update),
        Status::Failed { version, error } => {
            json!({ "state": "failed", "version": version, "error": error })
        }
    }
}

async fn ours(scenario: &Scenario, base: &str, side: &Side) -> Value {
    let platform = match scenario.platform {
        "darwin" => Platform::Macos,
        "win32" => Platform::Windows,
        "linux" => Platform::Linux,
        _ => Platform::Other,
    };
    let mut script = scenario.tools.clone();
    script["helper"] = json!(side.helper);
    let tools = Arc::new(Tools {
        script,
        helper: side.helper.to_str().unwrap().to_owned(),
        calls: Mutex::default(),
        spawned: Mutex::default(),
    });
    let logs = Arc::new(Mutex::new(Vec::new()));
    let progress = Arc::new(Mutex::new(Vec::new()));
    let language = Language::resolve(scenario.language, None);
    let (written, advanced) = (logs.clone(), progress.clone());
    let updater = AutoUpdater::new(Options {
        current_version: scenario.current.to_owned(),
        platform,
        arch: "arm64".to_owned(),
        executable: side.executable.clone(),
        appimage: (platform == Platform::Linux).then(|| side.appimage.to_str().unwrap().to_owned()),
        no_auto_update: scenario.no_auto_update,
        system_root: None,
        bundle_id: "io.craftech.agenthub".to_owned(),
        enabled: scenario.enabled,
        repo: None,
        api_base: Some(format!("{base}/{}", scenario.name)),
        temporary: side.temporary.clone(),
        min_asset_bytes: scenario.min_bytes,
        download_timeout: Duration::from_millis(scenario.timeout_ms),
        idle_timeout: Duration::from_millis(scenario.idle_ms),
        swap_helper: side.helper.clone(),
        trust: scenario.trust.as_ref().map(|(set, require)| {
            let value = hub_js::parse(&set.to_string()).unwrap();
            let set = parse_trust_set(&value, false, false).unwrap();
            Arc::new(Trust(set, *require)) as Arc<dyn TrustProvider>
        }),
        gate: scenario
            .gate
            .map(|(on, version, artifact)| Arc::new(Fixed(on, version, artifact)) as Arc<dyn Gate>),
        runner: tools.clone(),
        spawner: tools.clone(),
        alive: Arc::new(|pid| pid != GONE),
        new_id: Arc::new(|| "lq3x9-0a1b2c3d".to_owned()),
        language: Arc::new(move || language),
        on_progress: Arc::new(move |found| {
            advanced.lock().unwrap().push(match found {
                Advance::Available { version, page } => {
                    json!({ "state": "available", "version": version, "page": page })
                }
                Advance::Downloading {
                    version,
                    page,
                    received_bytes,
                    total_bytes,
                } => json!({ "state": "downloading", "version": version, "page": page,
                    "receivedBytes": received_bytes, "totalBytes": total_bytes }),
            });
        }),
        log: Arc::new(move |line| written.lock().unwrap().push(line.to_owned())),
    });
    let mut results = Vec::new();
    let mut update: Option<Downloaded> = None;
    for step in &scenario.steps {
        tools.calls.lock().unwrap().clear();
        let failed = |error: Error| json!({ "error": error.to_string() });
        let result = match *step {
            "check" => match updater.check().await {
                Ok(status) => {
                    let mut result = json!({ "ok": status_of(&status) });
                    if let Status::Downloaded(found) = status {
                        result["content"] = json!(sha(&fs::read(&found.path).unwrap()));
                        update = Some(*found);
                    }
                    result
                }
                Err(error) => failed(error),
            },
            // Without a download there is nothing to prepare nor to apply.
            "prepare" => match update.as_mut() {
                Some(found) => match updater.prepare(found).await {
                    Ok(Prepared::Ready) => {
                        json!({ "ok": { "state": "ready" }, "update": downloaded(found) })
                    }
                    Ok(Prepared::Postponed(code)) => json!({ "ok": { "state": "postponed",
                        "reasons": [{ "code": code }] }, "update": downloaded(found) }),
                    Err(error) => failed(error),
                },
                None => json!("nothing"),
            },
            "apply" => match update.as_ref() {
                Some(found) => match updater.apply(found) {
                    Ok(Outcome::External) => json!({ "ok": "external" }),
                    Ok(Outcome::Relaunch) => json!({ "ok": "relaunch" }),
                    Err(error) => failed(error),
                },
                None => json!("nothing"),
            },
            "bridges" => match updater.bridges_at_risk().await {
                Bridges::Count(count) => json!({ "ok": count }),
                Bridges::Unknown => json!({ "ok": null }),
            },
            "tamper" => {
                let found = update.as_ref().unwrap();
                fs::write(&found.path, vec![0; found.size as usize]).unwrap();
                json!({ "ok": null })
            }
            "later" => {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(2 * 3600)).await;
                tokio::time::resume();
                json!({ "ok": null })
            }
            "cleanup" => {
                updater.cleanup();
                let mut left: Vec<String> = fs::read_dir(&side.temporary)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect();
                left.sort();
                json!({ "ok": left })
            }
            other => panic!("unknown step {other}"),
        };
        let calls = tools.calls.lock().unwrap().clone();
        results.push(json!({ "result": result, "calls": calls }));
    }
    let logs = logs.lock().unwrap().clone();
    let progress = progress.lock().unwrap().clone();
    let spawned = tools.spawned.lock().unwrap().clone();
    json!({ "strategy": updater.strategy.name(), "results": results, "logs": logs,
        "progress": progress, "spawned": spawned })
}

/// The chunks of a transfer are not the same on both sides: the first and the last advance are.
fn ends_of(progress: &Value) -> Value {
    let all = progress.as_array().unwrap();
    let downloading: Vec<&Value> = all.iter().filter(|p| p["state"] == "downloading").collect();
    json!({ "available": all.iter().filter(|p| p["state"] == "available").collect::<Vec<_>>(),
        "first": downloading.first(), "last": downloading.last() })
}

/// The script of the listing of processes, with the pid of who asks replaced.
fn plain_powershell(found: &mut Value) {
    for result in found["results"].as_array_mut().unwrap() {
        for call in result["calls"].as_array_mut().unwrap() {
            let call = call.as_array_mut().unwrap();
            if !call[0].as_str().unwrap().contains("powershell") {
                continue;
            }
            call[0] = json!(call[0].as_str().unwrap().replace('/', "\\"));
            let encoded = call.last().unwrap().as_str().unwrap();
            let bytes = STANDARD.decode(encoded).unwrap();
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            let mut script = String::from_utf16(&units).unwrap();
            let from = script.find("-ne ").unwrap() + 4;
            let to = from + script[from..].find(' ').unwrap();
            script.replace_range(from..to, "<pid>");
            *call.last_mut().unwrap() = json!(script);
        }
    }
}

#[test]
fn updates_as_the_reference() {
    let server = Server::new();
    let scenarios = scenarios(&server.base);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let only = std::env::var("SCENARIO").ok();
    for scenario in scenarios
        .iter()
        .filter(|scenario| only.as_deref().is_none_or(|name| scenario.name == name))
    {
        server.served.lock().unwrap().routes = scenario.routes.iter().cloned().collect();
        let (theirs, mine) = (Side::new(scenario.platform), Side::new(scenario.platform));
        let mut tools = scenario.tools.clone();
        tools["helper"] = json!(theirs.helper);
        let input = json!({ "mode": "updater", "scenarios": [{
            "language": scenario.language,
            "options": { "current": scenario.current, "platform": scenario.platform, "arch": "arm64",
                "executable": theirs.executable,
                "appimage": (scenario.platform == "linux").then(|| theirs.appimage.clone()),
                "noAutoUpdate": scenario.no_auto_update, "enabled": scenario.enabled,
                "apiBase": format!("{}/{}", server.base, scenario.name),
                "temporary": theirs.temporary, "minBytes": scenario.min_bytes,
                "timeoutMs": scenario.timeout_ms, "idleMs": scenario.idle_ms },
            "trust": scenario.trust.as_ref().map(|(set, require)| json!({ "set": set, "require": require })),
            "gate": scenario.gate.map(|(enabled, version, digest)|
                json!({ "enabled": enabled, "version": version, "digest": digest })),
            "tools": tools,
            "steps": scenario.steps,
        }] });
        theirs.lock(scenario.read_only);
        mine.lock(scenario.read_only);
        server.taken();
        let mut expected = reference(&input)[0].take();
        let their_requests = server.taken();
        let their_image = fs::read(&theirs.appimage).ok();
        let mut found = runtime.block_on(ours(scenario, &server.base, &mine));
        let our_requests = server.taken();
        theirs.lock(false);
        mine.lock(false);
        expected["tree"] = theirs.tree();
        found["tree"] = mine.tree();
        plain_powershell(&mut expected);
        plain_powershell(&mut found);
        theirs.steady(&mut expected);
        mine.steady(&mut found);
        // A step that the reference cannot take without a download.
        for (number, result) in expected["results"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .enumerate()
        {
            if found["results"][number]["result"] == "nothing" {
                result["result"] = json!("nothing");
                result["calls"] = json!([]);
            }
        }
        // The digest says as much as the file and fits in a failure.
        for result in expected["results"].as_array_mut().unwrap() {
            if let Some(content) = result["result"]["content"].as_str() {
                let digest = sha(&STANDARD.decode(content).unwrap());
                result["result"]["content"] = json!(digest);
            }
        }
        expected["progress"] = ends_of(&expected["progress"]);
        found["progress"] = ends_of(&found["progress"]);
        assert_eq!(found, expected, "{}", scenario.name);
        assert_eq!(
            our_requests, their_requests,
            "requests of {}",
            scenario.name
        );
        assert_eq!(
            fs::read(&mine.appimage).ok(),
            their_image,
            "{}",
            scenario.name
        );
    }
}

#[test]
fn keeps_no_broken_download_as_the_reference() {
    let server = Server::new();
    let body = content();
    let cut = Reply {
        send: Some(100_000),
        ..ok(body.clone())
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for (name, reply, minimum) in [
        ("cut", cut, 1000),
        ("small", ok(body.clone()), 1_000_000),
        ("whole", ok(body.clone()), 1000),
    ] {
        server.served.lock().unwrap().routes = [(format!("/{name}"), vec![reply])].into();
        let scratch = Scratch::new();
        let url = format!("{}/{name}", server.base);
        server.taken();
        let expected = reference(&json!({ "mode": "download", "url": url,
            "target": scratch.0.join("theirs"), "expected": body.len(), "minBytes": minimum }));
        let their_requests = server.taken();
        let target = scratch.0.join("ours");
        let found = runtime.block_on(download_asset(Download {
            url: &url,
            target: &target,
            expected_bytes: Some(body.len() as u64),
            digest: None,
            min_bytes: minimum,
            timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(10),
            allow: &|_| true,
            progress: &|_| {},
        }));
        let error = found.err().map(|message| message.text(Language::Es));
        assert_eq!(
            json!({ "error": error, "left": target.exists() }),
            expected,
            "{name}"
        );
        assert_eq!(server.taken(), their_requests, "requests of {name}");
    }
}

#[test]
fn keeps_the_pure_rules_of_the_reference() {
    let scratch = Scratch::new();
    let installed = scratch.0.join("app.exe");
    fs::write(scratch.0.join("Uninstall Agent Hub.exe"), "").unwrap();
    let loopback = [
        "http://127.0.0.1:8/x",
        "https://[::1]/",
        "http://localhost/",
        "http://127.1/",
        "http://0x7f000001/",
        "http://127.0.0.2/",
        "ftp://127.0.0.1/",
        "http://user@127.0.0.1/",
        "http://127.0.0.1.example.test/",
        "nonsense",
        "",
    ];
    let feeds = [
        (None, None),
        (Some("http://127.0.0.1:9/a//"), None),
        (Some("http://127.0.0.1:9"), Some("a/b")),
        (Some("https://example.test/api"), Some("a/b")),
        (Some("relative"), Some("aguara-guazu/agent-hub")),
        (Some("http://["), None),
        (Some(""), Some("")),
        (None, Some("a/b")),
    ];
    let downloads = [
        ("https://github.com/x", false),
        ("http://github.com/x", false),
        ("https://a.githubusercontent.com/x", false),
        ("https://githubusercontent.com/x", false),
        ("https://github.com.example.test/x", false),
        ("http://127.0.0.1:9/x", true),
        ("http://127.0.0.1:10/x", true),
        ("https://github.com/x", true),
    ];
    let strategies = [
        (
            "darwin",
            "/Applications/Agent Hub.app/Contents/MacOS/Agent Hub",
            None,
        ),
        ("darwin", "/usr/bin/hub", None),
        ("darwin", "/Contents/MacOS/hub", None),
        ("linux", "/opt/hub", Some("/x.AppImage")),
        ("linux", "/opt/hub", Some("")),
        ("linux", "/opt/hub", None),
        ("win32", installed.to_str().unwrap(), None),
        ("win32", "/nowhere/app.exe", None),
        ("freebsd", "/opt/hub", None),
    ];
    let args: [&[&str]; 3] = [&[], &["--hidden", "x", "--updated"], &["a", "--updated"]];
    let reasons = [
        json!([]),
        json!([{ "code": "b", "count": 2 }, { "code": "a" }, { "code": "c", "count": 0 }]),
    ];
    let overrides = [
        [
            "/t/app",
            "/t/state",
            "/t/home",
            "/Applications/A.app",
            "/h/s",
            "/h",
        ],
        [
            "/Applications/A.app",
            "/t/s",
            "/t/h",
            "/Applications/A.app",
            "/h/s",
            "/h",
        ],
        ["/t/a", "/h/s/inner", "/t/h", "/A.app", "/h/s", "/h"],
        ["/t/a", "/t/s", "/", "/A.app", "/h/s", "/h"],
        ["/t/a", "/h/sx", "/t/h", "/A.app", "/h/s", "/x"],
    ];
    let texts = [
        ("githubHttp", Message::GithubHttp(500)),
        ("githubInvalid", Message::GithubInvalid),
        ("githubUnreachable", Message::GithubUnreachable),
        ("downloadHttp", Message::DownloadHttp(403)),
        ("badRange", Message::BadRange),
        ("incomplete", Message::Incomplete),
        ("tooSmall", Message::TooSmall(12)),
        ("hashMismatch", Message::HashMismatch),
        ("stalled", Message::Stalled),
        ("timedOut", Message::TimedOut),
        ("checkFailed", Message::CheckFailed),
        ("untrustedUrl", Message::UntrustedUrl("h.test".to_owned())),
        ("versionInvalid", Message::VersionInvalid("1.0".to_owned())),
        ("sizeMissing", Message::SizeMissing),
        ("stateCorrupt", Message::StateCorrupt),
        ("trustInvalid", Message::TrustInvalid),
        ("tooManyRedirects", Message::TooManyRedirects),
        ("manifestInvalid", Message::ManifestInvalid),
        ("manifestMissing", Message::ManifestMissing),
        ("signatureInvalid", Message::SignatureInvalid),
        ("digestMissing", Message::DigestMissing),
        ("bundleMismatch", Message::BundleMismatch),
        ("versionMismatch", Message::VersionMismatch),
        ("codesignInvalid", Message::CodesignInvalid),
        ("archMismatch", Message::ArchMismatch),
        ("helperInvalid", Message::HelperInvalid),
    ];
    let params = json!({ "status": 500, "bytes": 12, "host": "h.test", "version": "1.0" });
    let keys: Vec<Value> = texts
        .iter()
        .map(|(key, message)| {
            let mut params = params.clone();
            if let Message::DownloadHttp(status) = message {
                params["status"] = json!(status);
            }
            json!([key, params])
        })
        .collect();
    let locales = [
        ("auto", Some("en-US")),
        ("auto", Some("EN_gb")),
        ("auto", Some("es-AR")),
        ("auto", Some("fr")),
        ("auto", None),
        ("es", Some("en-US")),
        ("en", None),
    ];
    let expected = reference(
        &json!({ "mode": "pure", "texts": keys, "locales": locales, "loopback": loopback,
        "feeds": feeds.map(|(base, repo)| json!({ "apiBase": base, "repo": repo })),
        "downloads": downloads.map(|(url, local)|
            json!({ "url": url, "apiBase": "http://127.0.0.1:9", "loopback": local })),
        "strategies": strategies.map(|(platform, executable, appimage)|
            json!({ "platform": platform, "executable": executable, "appimage": appimage })),
        "args": args, "reasons": reasons,
        "overrides": overrides.map(|[install, state, home, real_install, real_state, real_home]|
            json!({ "install": install, "state": state, "home": home,
                "realInstall": real_install, "realState": real_state, "realHome": real_home })) }),
    );
    assert_eq!(json!(loopback.map(is_loopback_url)), expected["loopback"]);
    let found = feeds.map(|(base, repo)| {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let written = logs.clone();
        let log: hub_desktop::Log =
            Arc::new(move |line| written.lock().unwrap().push(line.to_owned()));
        let feed = resolve_feed(base, repo, &log);
        let logs = logs.lock().unwrap().clone();
        json!([feed.api_base, feed.repo, feed.loopback, logs])
    });
    assert_eq!(json!(found), expected["feeds"]);
    let found = downloads.map(|(url, local)| {
        let feed = Feed {
            api_base: "http://127.0.0.1:9".to_owned(),
            repo: "r".to_owned(),
            loopback: local,
        };
        is_trusted_download(&reqwest::Url::parse(url).unwrap(), &feed)
    });
    assert_eq!(json!(found), expected["downloads"]);
    let found = strategies.map(|(platform, executable, appimage)| {
        let platform = match platform {
            "darwin" => Platform::Macos,
            "linux" => Platform::Linux,
            "win32" => Platform::Windows,
            _ => Platform::Other,
        };
        let strategy = detect_strategy(platform, executable, appimage);
        json!([
            strategy.name(),
            asset_name(strategy, "arm64"),
            asset_name(strategy, "x64"),
            bundle_of(executable)
        ])
    });
    assert_eq!(json!(found), expected["strategies"]);
    let found = args.map(|list| {
        let list: Vec<String> = list.iter().map(|a| (*a).to_owned()).collect();
        json!([hidden_update_launch(&list), update_relaunch_args(&list)])
    });
    assert_eq!(json!(found), expected["args"]);
    let found = reasons.map(|list| {
        let list: Vec<UpdateReason> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|reason| UpdateReason {
                code: reason["code"].as_str().unwrap().to_owned(),
                count: reason["count"].as_i64(),
            })
            .collect();
        postponed_line(&list)
    });
    assert_eq!(json!(found), expected["reasons"]);
    let found = overrides.map(
        |[install, state, home, real_install, real_state, real_home]| {
            override_is_safe(&OverrideCheck {
                install: install.to_owned(),
                state: state.to_owned(),
                home: home.to_owned(),
                real_install: real_install.to_owned(),
                real_state: real_state.to_owned(),
                real_home: real_home.to_owned(),
            })
        },
    );
    assert_eq!(json!(found), expected["overrides"]);
    let found = [Language::Es, Language::En].map(|language| {
        let worded = texts.iter().map(|(_, message)| message.text(language));
        worded.collect::<Vec<_>>()
    });
    assert_eq!(json!(found), expected["texts"]);
    let found = locales.map(
        |(preference, locale)| match Language::resolve(preference, locale) {
            Language::Es => "es",
            Language::En => "en",
        },
    );
    assert_eq!(json!(found), expected["locales"]);
    assert_eq!(Strategy::Notify.name(), "notify");
}

struct Scripted {
    checks: Vec<&'static str>,
    applies: Vec<&'static str>,
    enabled: Vec<bool>,
    at: [AtomicUsize; 3],
    start: tokio::time::Instant,
    events: Mutex<Vec<Value>>,
}

impl Scripted {
    fn event(&self, kind: &str, what: &str) {
        let at = self.start.elapsed().as_millis() as u64;
        self.events.lock().unwrap().push(json!([at, kind, what]));
    }

    fn next(&self, list: usize) -> usize {
        self.at[list].fetch_add(1, Ordering::SeqCst)
    }
}

impl Updates for Scripted {
    fn check(&self) -> BoxFuture<'_, Result<Status, Error>> {
        Box::pin(async move {
            let answer = *self.checks.get(self.next(0)).unwrap_or(&"disabled");
            self.event("check", answer);
            let version = "2.0.0".to_owned();
            Ok(match answer {
                "throw" => return Err(Error::Update("boom".to_owned())),
                "failed" => Status::Failed {
                    version,
                    error: "fallo".to_owned(),
                },
                "available" => Status::Available {
                    version,
                    page: "p".to_owned(),
                },
                "up-to-date" => Status::UpToDate { version },
                "downloaded" => Status::Downloaded(Box::new(Downloaded {
                    version,
                    path: "p".into(),
                    strategy: Strategy::Dmg,
                    sha256: String::new(),
                    size: 0,
                    trust: hub_desktop::update::contract::TrustAuth::IntegrityOnly,
                    next_trust: None,
                    stage: None,
                })),
                _ => Status::Disabled,
            })
        })
    }

    fn apply<'a>(&'a self, _: &'a mut Downloaded) -> BoxFuture<'a, Result<Applied, Error>> {
        Box::pin(async move {
            let answer = *self.applies.get(self.next(1)).unwrap_or(&"done");
            self.event("apply", answer);
            Ok(match answer {
                "throw" => return Err(Error::Update("boom".to_owned())),
                "bridges" => Applied::Bridges,
                "done" => Applied::Done,
                _ => Applied::Waiting,
            })
        })
    }

    fn enabled(&self) -> Result<bool, Error> {
        Ok(*self.enabled.get(self.next(2)).unwrap_or(&true))
    }

    fn log(&self, line: &str) {
        self.event("log", line);
    }
}

struct Run {
    checks: Vec<&'static str>,
    applies: Vec<&'static str>,
    enabled: Vec<bool>,
    actions: Vec<(u64, &'static str)>,
    until: u64,
}

fn silent_runs() -> Vec<Run> {
    let hour = 3_600_000;
    let run = |checks: Vec<&'static str>, applies: Vec<&'static str>, until| Run {
        checks,
        applies,
        enabled: Vec::new(),
        actions: Vec::new(),
        until,
    };
    let mut waits = vec!["bridges"; 9];
    waits.extend(["waiting", "bridges", "bridges", "throw"]);
    let mut triggered = run(vec!["up-to-date"; 8], Vec::new(), 7 * hour);
    triggered.actions = vec![
        (10_001, "par"),
        (20_003, "muy pronto"),
        (70_007, "otra vez"),
        (200_009, "stop"),
        (300_011, "detenido"),
    ];
    let mut off = run(vec!["up-to-date"; 3], Vec::new(), 13 * hour);
    off.enabled = vec![true, false];
    let mut switched = run(vec!["downloaded"; 2], vec!["waiting"; 3], hour);
    switched.enabled = vec![true, true, false];
    switched.actions = vec![(100_001, "par")];
    vec![
        run(
            vec![
                "failed",
                "throw",
                "failed",
                "failed",
                "failed",
                "failed",
                "failed",
                "available",
                "up-to-date",
                "disabled",
            ],
            Vec::new(),
            20 * hour,
        ),
        run(
            vec!["downloaded", "downloaded", "disabled"],
            waits,
            3 * hour,
        ),
        run(vec!["downloaded"; 3], vec!["done"], hour),
        triggered,
        off,
        switched,
    ]
}

#[tokio::test(start_paused = true)]
async fn schedules_as_the_reference() {
    let runs = silent_runs();
    let input = json!({ "mode": "silent", "runs": runs.iter().map(|run| json!({
        "checks": run.checks, "applies": run.applies, "enabled": run.enabled,
        "actions": run.actions, "until": run.until })).collect::<Vec<_>>() });
    let expected = reference(&input);
    for (number, run) in runs.into_iter().enumerate() {
        let start = tokio::time::Instant::now();
        let updates = Arc::new(Scripted {
            checks: run.checks,
            applies: run.applies,
            enabled: run.enabled,
            at: Default::default(),
            start,
            events: Mutex::default(),
        });
        let silent = SilentUpdates::new(updates.clone());
        silent.start();
        for (when, what) in run.actions {
            tokio::time::sleep_until(start + Duration::from_millis(when)).await;
            if what == "stop" {
                silent.stop();
            } else {
                silent.trigger(what);
            }
        }
        tokio::time::sleep_until(start + Duration::from_millis(run.until)).await;
        silent.stop();
        let events = updates.events.lock().unwrap().clone();
        assert_eq!(json!(events), expected[number], "run {number}");
    }
}

struct Hinting {
    answers: Vec<(u16, &'static str)>,
    ready: Vec<bool>,
    random: f64,
    at: [AtomicUsize; 2],
    start: tokio::time::Instant,
    events: Mutex<Vec<Value>>,
}

impl Hints for Hinting {
    fn open(&self, query: String) -> BoxFuture<'_, Result<Answer, String>> {
        let at = self.start.elapsed().as_millis() as u64;
        self.events.lock().unwrap().push(json!([at, "open", query]));
        let answer = self
            .answers
            .get(self.at[0].fetch_add(1, Ordering::SeqCst))
            .copied();
        Box::pin(async move {
            match answer {
                None => std::future::pending().await,
                Some((0, _)) => Err("fetch failed".to_owned()),
                Some((status, body)) => Ok(Answer {
                    status,
                    body: body.to_owned(),
                }),
            }
        })
    }

    fn on_hint(&self) {
        let at = self.start.elapsed().as_millis() as u64;
        self.events.lock().unwrap().push(json!([at, "hint"]));
    }

    fn ready(&self) -> bool {
        let at = self.at[1].fetch_add(1, Ordering::SeqCst);
        *self.ready.get(at).unwrap_or(&true)
    }

    fn random(&self) -> f64 {
        self.random
    }
}

type Answers = Vec<(u16, &'static str)>;

#[tokio::test(start_paused = true)]
async fn listens_as_the_reference() {
    let runs: Vec<(Answers, Vec<bool>, f64, u64)> = vec![
        (
            vec![
                (204, ""),
                (204, ""),
                (200, r#"{"generation":3}"#),
                (200, r#"{"generation":3}"#),
                (200, r#"{"generation":2}"#),
                (200, r#"{"generation":9}"#),
            ],
            Vec::new(),
            0.5,
            20_000,
        ),
        (
            vec![(200, r#"{"generation":5}"#), (200, r#"{"generation":6}"#)],
            vec![false, false, true],
            0.0,
            20_000,
        ),
        (
            vec![
                (500, ""),
                (0, ""),
                (200, "{"),
                (200, r#"{"generation":-1}"#),
                (200, r#"{"generation":1.5}"#),
                (200, r#"{"generation":"2"}"#),
                (404, ""),
                (503, ""),
                (204, ""),
                (500, ""),
                (200, r#"{"generation":1}"#),
            ],
            Vec::new(),
            0.999,
            200_000,
        ),
    ];
    let input = json!({ "mode": "hints", "runs": runs.iter().map(|(answers, ready, random, until)|
        json!({ "answers": answers.iter().map(|(status, body)|
            json!({ "status": status, "body": body })).collect::<Vec<_>>(),
            "ready": ready, "random": random, "until": until })).collect::<Vec<_>>() });
    let expected = reference(&input);
    for (number, (answers, ready, random, until)) in runs.into_iter().enumerate() {
        let start = tokio::time::Instant::now();
        let hints = Arc::new(Hinting {
            answers,
            ready,
            random,
            at: Default::default(),
            start,
            events: Mutex::default(),
        });
        let listener = UpdateHintListener::new(hints.clone());
        listener.start();
        tokio::time::sleep_until(start + Duration::from_millis(until)).await;
        listener.stop();
        let events = hints.events.lock().unwrap().clone();
        assert_eq!(json!(events), expected[number], "run {number}");
    }
}
