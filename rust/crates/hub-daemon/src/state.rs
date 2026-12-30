//! What the daemon keeps in its state directory (`state.ts`): the machine credentials, the last
//! snapshot of each agent (the degraded mode), what it wrote for each one and the stable port and
//! token of each listener. Files are shared with 1.0.x and replaced atomically.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_gateway::platform::rename_retry;
use hub_js::JsValue;
use hub_js::pretty;
use sha2::{Digest, Sha256};

use crate::Error;
use crate::js::{coerce, field, number, object, set, strings, text};

pub const STATE_VERSION: u64 = 1;
pub const GATEWAY_TOKEN_BYTES: usize = 32;
/// Ports tried above the base before giving up.
pub const PORT_SCAN_RANGE: i64 = 200;
pub const HUB_DB_FILE: &str = "hub.db";

#[derive(Clone)]
pub struct Credentials {
    pub control_plane_url: String,
    pub machine_id: String,
    pub user_email: String,
    pub token: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&hub_js::stringify(&self.describe()))
    }
}

impl Credentials {
    /// The token is reduced to whether there is one.
    pub fn describe(&self) -> JsValue {
        let token = if self.token.is_empty() {
            "ausente"
        } else {
            "presente"
        };
        object([
            ("control_plane_url", text(&self.control_plane_url)),
            ("machine_id", text(&self.machine_id)),
            ("user_email", text(&self.user_email)),
            ("token", text(token)),
        ])
    }
}

/// What the daemon wrote for one agent the last time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManagedFiles {
    pub agent_id: String,
    pub cli_kind: String,
    pub home: String,
    pub written: Vec<String>,
    pub removed: Vec<String>,
    pub drift: Vec<String>,
}

impl ManagedFiles {
    fn to_value(&self) -> JsValue {
        let list = |items: &[String]| JsValue::Array(items.iter().map(|item| text(item)).collect());
        object([
            ("agent_id", text(&self.agent_id)),
            ("cli_kind", text(&self.cli_kind)),
            ("home", text(&self.home)),
            ("written", list(&self.written)),
            ("removed", list(&self.removed)),
            ("drift", list(&self.drift)),
        ])
    }

    fn from_value(value: &JsValue) -> Self {
        Self {
            agent_id: field(value, "agent_id"),
            cli_kind: field(value, "cli_kind"),
            home: field(value, "home"),
            written: strings(value.get("written")),
            removed: strings(value.get("removed")),
            drift: strings(value.get("drift")),
        }
    }
}

fn safe_name(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || c == '-' || c == '_' => c,
            _ => '_',
        })
        .collect();
    if cleaned.is_empty() {
        "sin_id".to_owned()
    } else {
        cleaned
    }
}

/// Ids of the agents of a bootstrap answer, in their order.
pub fn agent_ids(agents: &[JsValue]) -> Vec<String> {
    agents
        .iter()
        .filter_map(|agent| agent.get("id"))
        .filter(|id| match id {
            JsValue::Null | JsValue::Bool(false) => false,
            JsValue::Number(found) => *found != 0.0 && !found.is_nan(),
            JsValue::String(text) => !text.units().is_empty(),
            _ => true,
        })
        .map(coerce)
        .collect()
}

/// `os.tmpdir()`: without the variables it is `/tmp`, not the directory of the user.
fn temporary_directory() -> PathBuf {
    if cfg!(windows) {
        return std::env::temp_dir();
    }
    ["TMPDIR", "TMP", "TEMP"]
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()))
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

pub fn port_is_free(port: u16, host: &str) -> bool {
    TcpListener::bind((host, port)).is_ok()
}

fn read_json(path: &Path) -> Option<JsValue> {
    let raw = std::fs::read(path).ok()?;
    // A corrupt state file counts as absent.
    hub_js::parse(&String::from_utf8_lossy(&raw))
        .ok()
        .filter(|value| matches!(value, JsValue::Object(_)))
}

fn read_or_empty(path: &Path) -> JsValue {
    read_json(path).unwrap_or_else(|| JsValue::Object(Vec::new()))
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Held across every read, change and rewrite of a state file, for all the instances of a process.
fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    static FILES: Mutex<()> = Mutex::new(());
    // The guard protects no data in memory.
    FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A temporary file beside the target and a rename, private to the user.
fn write_json(path: &Path, payload: &JsValue) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("ruta sin directorio"))?;
    std::fs::create_dir_all(parent)?;
    restrict(parent, 0o700)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let write = WRITES.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{name}.{}.{millis}{write}.tmp",
        std::process::id()
    ));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(format!("{}\n", pretty(payload)).as_bytes())?;
        file.sync_all()?;
        drop(file);
        rename_retry(&temporary, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written?;
    restrict(path, 0o600)
}

fn random_token() -> io::Result<String> {
    let mut bytes = [0; GATEWAY_TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|_| io::Error::other("no hay una fuente de azar"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub struct DaemonState {
    root: PathBuf,
}

impl DaemonState {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn credentials_path(&self) -> PathBuf {
        self.root.join("credentials.json")
    }

    pub fn snapshots_dir(&self) -> PathBuf {
        self.root.join("snapshots")
    }

    pub fn agents_path(&self) -> PathBuf {
        self.root.join("agents.json")
    }

    pub fn managed_path(&self) -> PathBuf {
        self.root.join("managed.json")
    }

    pub fn ports_path(&self) -> PathBuf {
        self.root.join("ports.json")
    }

    pub fn gateway_tokens_path(&self) -> PathBuf {
        self.root.join("gateway_tokens.json")
    }

    pub fn hub_path(&self) -> PathBuf {
        self.root.join("hub.json")
    }

    pub fn hub_db_path(&self) -> PathBuf {
        self.root.join(HUB_DB_FILE)
    }

    /// The ToolHive control socket of this state directory.
    pub fn toolhive_socket_path(&self) -> PathBuf {
        let digest = hex::encode(Sha256::digest(self.root.to_string_lossy().as_bytes()));
        temporary_directory().join(format!("agenthub-{}.sock", &digest[..10]))
    }

    pub fn snapshot_path(&self, agent_id: &str) -> PathBuf {
        self.snapshots_dir()
            .join(format!("{}.json", safe_name(agent_id)))
    }

    pub fn load_credentials(&self) -> Option<Credentials> {
        let payload = read_json(&self.credentials_path())?;
        let token = field(&payload, "token");
        (!token.is_empty()).then(|| Credentials {
            control_plane_url: field(&payload, "control_plane_url"),
            machine_id: field(&payload, "machine_id"),
            user_email: field(&payload, "user_email"),
            token,
        })
    }

    pub fn save_credentials(&self, credentials: &Credentials) -> io::Result<()> {
        write_json(
            &self.credentials_path(),
            &object([
                ("version", number(STATE_VERSION)),
                ("control_plane_url", text(&credentials.control_plane_url)),
                ("machine_id", text(&credentials.machine_id)),
                ("user_email", text(&credentials.user_email)),
                ("token", text(&credentials.token)),
            ]),
        )
    }

    pub fn clear_credentials(&self) -> io::Result<()> {
        remove_if_present(&self.credentials_path())
    }

    pub fn save_snapshot(&self, snapshot: &JsValue) -> Result<(), Error> {
        let agent_id = field(snapshot, "agent_instance_id");
        if agent_id.is_empty() {
            return Err(Error("el snapshot no trae agent_instance_id".into()));
        }
        write_json(&self.snapshot_path(&agent_id), snapshot)
            .map_err(|error| Error(error.to_string()))
    }

    pub fn load_snapshot(&self, agent_id: &str) -> Option<JsValue> {
        read_json(&self.snapshot_path(agent_id))
    }

    /// The `known_hash` of the next request; empty without a snapshot.
    pub fn known_hash(&self, agent_id: &str) -> String {
        self.load_snapshot(agent_id)
            .map(|snapshot| field(&snapshot, "snapshot_hash"))
            .unwrap_or_default()
    }

    pub fn snapshot_agent_ids(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.snapshots_dir()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".json"))
            .collect();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        names
            .into_iter()
            .filter_map(|name| {
                let payload = read_json(&self.snapshots_dir().join(&name))?;
                Some(match payload.get("agent_instance_id") {
                    None | Some(JsValue::Null) => {
                        name.strip_suffix(".json").unwrap_or(&name).to_owned()
                    }
                    Some(id) => coerce(id),
                })
            })
            .collect()
    }

    pub fn all_snapshots(&self) -> Vec<(String, JsValue)> {
        self.snapshot_agent_ids()
            .into_iter()
            .filter_map(|id| self.load_snapshot(&id).map(|snapshot| (id, snapshot)))
            .collect()
    }

    pub fn drop_snapshot(&self, agent_id: &str) -> io::Result<()> {
        remove_if_present(&self.snapshot_path(agent_id))
    }

    pub fn save_agents(&self, agents: &[JsValue]) -> io::Result<()> {
        let payload = object([
            ("version", number(STATE_VERSION)),
            ("agents", JsValue::Array(agents.to_vec())),
        ]);
        write_json(&self.agents_path(), &payload)
    }

    pub fn load_agents(&self) -> Vec<JsValue> {
        list_of(&self.agents_path())
    }

    pub fn record_managed(&self, entry: ManagedFiles) -> io::Result<()> {
        let _files = exclusive();
        let current: BTreeMap<Vec<u16>, ManagedFiles> = self
            .load_managed()
            .into_iter()
            .chain([entry])
            .map(|item| (item.agent_id.encode_utf16().collect(), item))
            .collect();
        let agents = current.into_values().map(|item| item.to_value()).collect();
        let payload = object([
            ("version", number(STATE_VERSION)),
            ("agents", JsValue::Array(agents)),
        ]);
        write_json(&self.managed_path(), &payload)
    }

    pub fn load_managed(&self) -> Vec<ManagedFiles> {
        list_of(&self.managed_path())
            .iter()
            .map(ManagedFiles::from_value)
            .collect()
    }

    /// The token that protects the local listener of an agent, created on first use.
    pub fn gateway_token(&self, agent_id: &str) -> io::Result<String> {
        let _files = exclusive();
        let tokens = read_or_empty(&self.gateway_tokens_path());
        if let Some(found) = tokens.get(agent_id).and_then(JsValue::as_str_units) {
            let found = found.to_string_lossy();
            if !found.is_empty() {
                return Ok(found);
            }
        }
        self.new_gateway_token(agent_id)
    }

    pub fn rotate_gateway_token(&self, agent_id: &str) -> io::Result<String> {
        let _files = exclusive();
        self.new_gateway_token(agent_id)
    }

    fn new_gateway_token(&self, agent_id: &str) -> io::Result<String> {
        let mut tokens = read_or_empty(&self.gateway_tokens_path());
        let token = random_token()?;
        set(&mut tokens, agent_id, text(&token));
        write_json(&self.gateway_tokens_path(), &tokens)?;
        Ok(token)
    }

    pub fn drop_gateway_token(&self, agent_id: &str) -> io::Result<()> {
        let _files = exclusive();
        let mut tokens = read_or_empty(&self.gateway_tokens_path());
        let JsValue::Object(entries) = &mut tokens else {
            return Ok(());
        };
        let name = hub_js::JsString::from(agent_id);
        let before = entries.len();
        entries.retain(|(key, _)| *key != name);
        if entries.len() == before {
            return Ok(());
        }
        write_json(&self.gateway_tokens_path(), &tokens)
    }

    /// The secret of the local hub, created on first use.
    pub fn hub_secret(&self) -> io::Result<String> {
        let _files = exclusive();
        let mut payload = read_or_empty(&self.hub_path());
        if let Some(found) = payload.get("jwt_secret").and_then(JsValue::as_str_units) {
            let found = found.to_string_lossy();
            if !found.is_empty() {
                return Ok(found);
            }
        }
        let secret = random_token()?;
        set(&mut payload, "jwt_secret", text(&secret));
        write_json(&self.hub_path(), &payload)?;
        Ok(secret)
    }

    pub fn hub_prepared(&self) -> bool {
        match read_or_empty(&self.hub_path()).get("jwt_secret") {
            None | Some(JsValue::Null | JsValue::Bool(false)) => false,
            Some(JsValue::String(secret)) => !secret.to_string_lossy().is_empty(),
            Some(JsValue::Number(found)) => *found != 0.0 && !found.is_nan(),
            Some(_) => true,
        }
    }

    /// The stable port of an agent's listener: the assigned one, or the first above `base_port`
    /// that no other agent holds and `is_free` accepts.
    pub fn port_for(
        &self,
        agent_id: &str,
        base_port: i64,
        is_free: impl Fn(i64) -> bool,
    ) -> Result<i64, Error> {
        let _files = exclusive();
        let mut assigned = self.ports();
        if let Some((_, port)) = assigned.iter().find(|(agent, _)| agent == agent_id) {
            return Ok(*port);
        }
        let mut port = base_port;
        while assigned.iter().any(|(_, used)| *used == port) || !is_free(port) {
            port += 1;
            if port > base_port + PORT_SCAN_RANGE {
                return Err(Error(format!(
                    "no hay ningún puerto libre entre {base_port} y {}",
                    base_port + PORT_SCAN_RANGE
                )));
            }
        }
        assigned.push((agent_id.to_owned(), port));
        assigned.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
        let ports = assigned
            .into_iter()
            .map(|(agent, port)| (agent.as_str().into(), JsValue::Number(port as f64)))
            .collect();
        let payload = object([
            ("version", number(STATE_VERSION)),
            ("ports", JsValue::Object(ports)),
        ]);
        write_json(&self.ports_path(), &payload).map_err(|error| Error(error.to_string()))?;
        Ok(port)
    }

    /// The assigned ports by agent.
    pub fn ports(&self) -> Vec<(String, i64)> {
        let payload = read_or_empty(&self.ports_path());
        let Some(JsValue::Object(entries)) = payload.get("ports") else {
            return Vec::new();
        };
        entries
            .iter()
            .filter_map(|(agent, port)| match port {
                JsValue::Number(port) => Some((agent.to_string_lossy(), *port as i64)),
                _ => None,
            })
            .collect()
    }

    /// The summary of `agenthub status`, without secrets.
    pub fn describe(&self) -> JsValue {
        let snapshots = self
            .all_snapshots()
            .into_iter()
            .map(|(agent, snapshot)| {
                let hash = field(&snapshot, "snapshot_hash");
                (agent.as_str().into(), text(&hash))
            })
            .collect();
        let ports = self
            .ports()
            .into_iter()
            .map(|(agent, port)| (agent.as_str().into(), JsValue::Number(port as f64)))
            .collect();
        object([
            ("state_dir", text(&self.root.to_string_lossy())),
            (
                "credentials",
                self.load_credentials()
                    .map_or(JsValue::Null, |found| found.describe()),
            ),
            ("snapshots", JsValue::Object(snapshots)),
            ("ports", JsValue::Object(ports)),
        ])
    }
}

fn list_of(path: &Path) -> Vec<JsValue> {
    match read_or_empty(path).get("agents") {
        Some(JsValue::Array(agents)) => agents.clone(),
        _ => Vec::new(),
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
