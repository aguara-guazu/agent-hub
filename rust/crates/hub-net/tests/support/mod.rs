//! Line-delimited JSON processes running the real 1.0.1 hub, shared by the interop tests.
#![allow(dead_code, unused_macros)]

use std::collections::VecDeque;
use std::error::Error;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::JsValue;
use hub_net::{Identity, JoinLeader, NetError, sign};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

pub struct JsonProcess {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    buffered: VecDeque<JsValue>,
    next_id: u64,
}

impl Drop for JsonProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl JsonProcess {
    pub async fn spawn(mut command: Command) -> TestResult<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("child has no stdin"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("child has no stdout"))?;
        Ok(Self {
            child,
            stdin,
            lines: BufReader::new(output).lines(),
            buffered: VecDeque::new(),
            next_id: 1,
        })
    }

    pub async fn command(&mut self, value: JsValue) -> TestResult<JsValue> {
        let id = self.send(value).await?;
        self.reply(id).await
    }

    /// Writes a command without waiting; `reply` collects its answer.
    pub async fn send(&mut self, mut value: JsValue) -> TestResult<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let JsValue::Object(fields) = &mut value else {
            return Err(std::io::Error::other("command is not an object").into());
        };
        fields.push(("id".into(), JsValue::Number(id as f64)));
        self.stdin
            .write_all(hub_js::stringify(&value).as_bytes())
            .await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;
        Ok(id)
    }

    pub async fn reply(&mut self, id: u64) -> TestResult<JsValue> {
        if let Some(index) = self
            .buffered
            .iter()
            .position(|item| number_field(item, "id") == Some(id as f64))
        {
            return self
                .buffered
                .remove(index)
                .ok_or_else(|| std::io::Error::other("buffered reply disappeared").into());
        }
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await??
                .ok_or_else(|| std::io::Error::other("child exited before command reply"))?;
            let item = hub_js::parse(&line)?;
            if number_field(&item, "id") == Some(id as f64) {
                if !matches!(item.get("ok"), Some(JsValue::Bool(true))) {
                    return Err(std::io::Error::other(format!(
                        "Node command failed: {}",
                        hub_js::stringify(&item)
                    ))
                    .into());
                }
                return Ok(item);
            }
            self.buffered.push_back(item);
        }
    }

    pub async fn event(&mut self, name: &str) -> TestResult<JsValue> {
        if let Some(index) = self
            .buffered
            .iter()
            .position(|value| text_field(value, "event").as_deref() == Some(name))
        {
            return self
                .buffered
                .remove(index)
                .ok_or_else(|| std::io::Error::other("buffered event disappeared").into());
        }
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await??
                .ok_or_else(|| std::io::Error::other("child exited before expected event"))?;
            let value = hub_js::parse(&line)?;
            if text_field(&value, "event").as_deref() == Some(name) {
                return Ok(value);
            }
            self.buffered.push_back(value);
        }
    }

    pub async fn frame(&mut self, marker: &str) -> TestResult<JsValue> {
        if let Some(index) = self.buffered.iter().position(|value| {
            text_field(value, "event").as_deref() == Some("frame")
                && text_field(value, "marker").as_deref() == Some(marker)
        }) {
            return self
                .buffered
                .remove(index)
                .ok_or_else(|| std::io::Error::other("buffered frame disappeared").into());
        }
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await??
                .ok_or_else(|| std::io::Error::other("child exited before expected frame"))?;
            let value = hub_js::parse(&line)?;
            if text_field(&value, "event").as_deref() == Some("frame")
                && text_field(&value, "marker").as_deref() == Some(marker)
            {
                return Ok(value);
            }
            self.buffered.push_back(value);
        }
    }

    pub async fn kill(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

pub struct Fixture {
    root: PathBuf,
}

impl Fixture {
    pub fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn repository() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

pub async fn build_fixture() -> TestResult<Fixture> {
    let repository = repository();
    let prepared = ["esbuild", "hyperdht", "hyperswarm"]
        .iter()
        .all(|package| repository.join("node_modules").join(package).exists());
    if !prepared {
        return Err(std::io::Error::other(format!(
            "faltan dependencias para interop 1.0.1; ejecutá `npm ci --prefix {}` antes de las pruebas",
            repository.display()
        ))
        .into());
    }
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "agenthub-hub-net-1.0.1-{}-{}-{}",
        std::process::id(),
        BUILDS.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&root)?;
    let status = Command::new("node")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/build-reference.mjs"))
        .arg(&repository)
        .arg(&root)
        .current_dir(&repository)
        .status()
        .await?;
    if !status.success() {
        return Err(std::io::Error::other("no se pudo armar el fixture 1.0.1").into());
    }
    Ok(Fixture { root })
}

pub async fn bootstrap(fixture: &Fixture) -> TestResult<(JsonProcess, u16)> {
    let mut command = Command::new("node");
    command.arg(fixture.path("node/bootstrap.mjs"));
    let mut process = JsonProcess::spawn(command).await?;
    let ready = process.event("ready").await?;
    let port = number_field(&ready, "bootstrap_port")
        .ok_or_else(|| std::io::Error::other("bootstrap port missing"))? as u16;
    Ok((process, port))
}

pub fn text_field(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .and_then(|text| text.to_utf8())
}

pub fn number_field(value: &JsValue, key: &str) -> Option<f64> {
    match value.get(key) {
        Some(JsValue::Number(number)) => Some(*number),
        _ => None,
    }
}

pub fn command(fields: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

pub fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

pub fn node_command(name: &str, fields: Vec<(&str, JsValue)>) -> JsValue {
    let mut all = vec![("cmd", text(name))];
    all.extend(fields);
    command(all)
}

/// The whole 1.0.2 hub of `stack.mjs`, with its own data directory and `HOME`.
pub async fn stack(fixture: &Fixture, bootstrap: u16) -> TestResult<JsonProcess> {
    let data = fixture.path("data");
    std::fs::create_dir_all(&data)?;
    let mut command = Command::new("node");
    command
        .arg(fixture.path("node/stack.mjs"))
        .arg(bootstrap.to_string())
        .arg(&data)
        .env("HOME", &data);
    let mut process = JsonProcess::spawn(command).await?;
    process.event("ready").await?;
    Ok(process)
}

/// The Sharing switch of `stack.mjs`.
pub fn toggle(on: bool) -> JsValue {
    node_command("sharing", vec![("on", JsValue::Bool(on))])
}

pub fn public(identity: &InterhubPeerIdentity) -> JsValue {
    command(vec![
        ("id", text(&identity.id)),
        ("signing", text(&identity.signing)),
        ("encryption", text(&identity.encryption)),
        ("name", text(&identity.name)),
    ])
}

/// The roster of a channel of `creator` that has just admitted `joiner`, signed by the creator.
pub fn signed_roster(
    creator: &Identity,
    channel_id: &str,
    joiner: &InterhubPeerIdentity,
    leader: &JoinLeader,
) -> Result<JsValue, NetError> {
    let owner = creator.public();
    let at = "1970-01-01T00:00:00.000Z";
    let member = |peer: &InterhubPeerIdentity, session: JsValue, label: JsValue| {
        command(vec![
            ("hub_id", text(&peer.id)),
            ("peer_identity", public(peer)),
            ("leader_session_id", session),
            ("leader_label", label),
            ("joined_at", text(at)),
        ])
    };
    let mut roster = command(vec![
        ("version", JsValue::Number(1.0)),
        (
            "channel",
            command(vec![
                ("id", text(channel_id)),
                ("name", text("canal")),
                ("description", JsValue::Null),
                ("creator_hub_id", text(&owner.id)),
                ("created_at", text(at)),
            ]),
        ),
        (
            "members",
            JsValue::Array(vec![
                member(owner, text("rust-leader"), text("Rust leader")),
                member(
                    joiner,
                    JsValue::String(leader.id.clone()),
                    JsValue::String(leader.label.clone()),
                ),
            ]),
        ),
        ("issued_at", text(at)),
    ]);
    let signature = sign(&roster, creator)?;
    if let JsValue::Object(entries) = &mut roster {
        entries.push(("signature".into(), text(&signature)));
    }
    Ok(roster)
}

/// `MemberPort` for a join port of a test that keeps no channels: every hub is a member.
macro_rules! every_hub_is_a_member {
    ($port:ty) => {
        impl hub_net::MemberPort for $port {
            fn local_hub_id(&self) -> hub_net::NetFuture<'_, String> {
                Box::pin(async { Ok(String::new()) })
            }

            fn is_member<'a>(&'a self, _: &'a str, _: &'a str) -> hub_net::NetFuture<'a, bool> {
                Box::pin(async { Ok(true) })
            }

            fn member_channels(&self) -> hub_net::NetFuture<'_, Vec<String>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn member<'a>(
                &'a self,
                _: &'a str,
                _: &'a str,
            ) -> hub_net::NetFuture<'a, Option<hub_net::MemberRecord>> {
                Box::pin(async { Ok(None) })
            }

            fn channel_creator<'a>(&'a self, _: &'a str) -> hub_net::NetFuture<'a, Option<String>> {
                Box::pin(async { Ok(None) })
            }
        }
    };
}
