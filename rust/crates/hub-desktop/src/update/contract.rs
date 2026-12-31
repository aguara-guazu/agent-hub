//! `update-contract.ts`: the types of `update/transaction.json`, of the blacklist and of the
//! markers, with their strict validation. A value that 1.0.3 refuses is refused here with the same
//! text, and what is written keeps the order of the properties.

use hub_js::JsValue;

pub const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Staged,
    WatchdogReady,
    SwapIntent,
    Swapped,
    Launched,
    Admitting,
    Admitted,
    Healthy,
    Done,
    RolledBack,
    Ambiguous,
}

impl Phase {
    pub const ALL: [Self; 11] = [
        Self::Staged,
        Self::WatchdogReady,
        Self::SwapIntent,
        Self::Swapped,
        Self::Launched,
        Self::Admitting,
        Self::Admitted,
        Self::Healthy,
        Self::Done,
        Self::RolledBack,
        Self::Ambiguous,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::WatchdogReady => "watchdog_ready",
            Self::SwapIntent => "swap_intent",
            Self::Swapped => "swapped",
            Self::Launched => "launched",
            Self::Admitting => "admitting",
            Self::Admitted => "admitted",
            Self::Healthy => "healthy",
            Self::Done => "done",
            Self::RolledBack => "rolled_back",
            Self::Ambiguous => "ambiguous",
        }
    }

    pub fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|phase| phase.name() == name)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::RolledBack | Self::Ambiguous)
    }

    /// Position in the sequence; the terminal phases have none and rank below it.
    pub fn rank(self) -> i8 {
        if self.is_terminal() { -1 } else { self as i8 }
    }

    /// Between the swap and the confirmation: the new version runs and can still be taken back.
    pub fn after_swap(self) -> bool {
        matches!(
            self,
            Self::Swapped | Self::Launched | Self::Admitting | Self::Admitted
        )
    }

    /// One durable step at a time; a terminal outcome is recorded from any step before it.
    pub fn can_advance(self, to: Self) -> bool {
        if self.is_terminal() {
            return self == to;
        }
        match to {
            Self::Ambiguous => true,
            Self::RolledBack => self.after_swap(),
            _ => to == self || to.rank() == self.rank() + 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustAuth {
    IntegrityOnly,
    PublisherAuthenticated,
}

impl TrustAuth {
    pub fn name(self) -> &'static str {
        match self {
            Self::IntegrityOnly => "integrity_only",
            Self::PublisherAuthenticated => "publisher_authenticated",
        }
    }
}

/// A process: the start time tells it apart from another one with the same PID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub pid: u32,
    pub start: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustKey {
    pub id: String,
    pub ed25519_spki_b64: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustSet {
    pub keys: Vec<TrustKey>,
    pub revoked: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub version: String,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Downloaded {
    pub version: String,
    pub digest: String,
    pub size: u64,
    pub auth: TrustAuth,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub installed: String,
    pub incoming: String,
    pub runtime_old: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    pub id: String,
    pub phase: Phase,
    pub from: Installed,
    pub to: Downloaded,
    pub paths: Paths,
    pub old_app: Identity,
    pub new_app: Option<Identity>,
    pub watchdog: Option<Identity>,
    /// Keys announced by a signed version, adopted once it is healthy.
    pub next_trust: Option<TrustSet>,
    pub updated_at: String,
}

pub fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

pub fn object<const N: usize>(entries: [(&str, JsValue); N]) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

/// The text of a property that is a string.
pub fn string_at(value: &JsValue, key: &str) -> Option<String> {
    Some(value.get(key)?.as_str_units()?.to_string_lossy())
}

/// The number of a property that is a safe integer.
pub fn integer_at(value: &JsValue, key: &str) -> Option<f64> {
    match value.get(key) {
        Some(JsValue::Number(found)) if found.fract() == 0.0 && found.abs() <= MAX_SAFE_INTEGER => {
            Some(*found)
        }
        _ => None,
    }
}

/// Whether the object has no other property; else the first one that is not expected.
pub fn unknown_key(value: &JsValue, allowed: &[&str]) -> Option<String> {
    let JsValue::Object(entries) = value else {
        return None;
    };
    entries
        .iter()
        .map(|(key, _)| key.to_string_lossy())
        .find(|key| !allowed.contains(&key.as_str()))
}

fn is_object(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|value| matches!(value, JsValue::Object(_)))
}

/// MAJOR.MINOR.PATCH without leading zeros, prerelease nor build, each a safe integer.
pub fn semver(version: &str) -> Option<[u64; 3]> {
    let mut parts = [0; 3];
    let mut found = version.split('.');
    for part in &mut parts {
        let digits = found.next()?;
        let canonical = !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && (digits.len() == 1 || !digits.starts_with('0'));
        *part = canonical.then(|| digits.parse().ok()).flatten()?;
        if *part > 9_007_199_254_740_991 {
            return None;
        }
    }
    found.next().is_none().then_some(parts)
}

pub fn is_semver(version: &str) -> bool {
    semver(version).is_some()
}

fn is_transaction_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

pub fn is_hex64(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_key_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn is_base64(value: &str) -> bool {
    let body = value.trim_end_matches('=');
    !body.is_empty()
        && value.len() - body.len() <= 2
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/".contains(&byte))
}

/// `YYYY-MM-DDTHH:MM:SS(.f+)?Z`.
pub fn is_iso_utc(at: &str) -> bool {
    let bytes = at.as_bytes();
    let shape = b"0000-00-00T00:00:00";
    let fixed = bytes.len() > shape.len()
        && shape.iter().zip(bytes).all(|(wanted, found)| match wanted {
            b'0' => found.is_ascii_digit(),
            _ => wanted == found,
        });
    fixed
        && at[shape.len()..].strip_suffix('Z').is_some_and(|fraction| {
            fraction.is_empty()
                || fraction.strip_prefix('.').is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
}

/// `path.posix.join`, without the trailing slash.
pub fn joined(parts: &[&str]) -> String {
    let whole = parts.join("/");
    let mut kept: Vec<&str> = Vec::new();
    for part in whole.split('/') {
        match part {
            "" | "." => {}
            ".." if kept.last().is_some_and(|last| *last != "..") => {
                kept.pop();
            }
            ".." if whole.starts_with('/') => {}
            part => kept.push(part),
        }
    }
    let body = kept.join("/");
    if whole.starts_with('/') {
        format!("/{body}")
    } else if body.is_empty() {
        ".".to_owned()
    } else {
        body
    }
}

/// `path.posix.basename`.
pub fn base_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// `path.posix.dirname`.
pub fn dir_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => "/",
        Some(at) => &trimmed[..at],
        None if path.starts_with('/') => "/",
        None => ".",
    }
}

/// The only place that builds the name of the stage and backup of a transaction.
pub fn incoming_path(installed: &str, id: &str) -> String {
    let name = format!("{}.incoming-{id}", base_name(installed));
    joined(&[dir_name(installed), &name])
}

pub fn incoming_prefix(installed: &str) -> String {
    format!("{}.incoming-", base_name(installed))
}

fn identity(value: Option<&JsValue>, label: &str) -> Result<Identity, String> {
    let invalid = || format!("{label} inválido");
    let value = is_object(value).ok_or_else(invalid)?;
    if let Some(key) = unknown_key(value, &["pid", "start"]) {
        return Err(format!("{label}: campo desconocido {key}"));
    }
    let pid = integer_at(value, "pid").filter(|pid| *pid > 1.0 && *pid <= f64::from(u32::MAX));
    let start = string_at(value, "start").filter(|start| !start.is_empty());
    match (pid, start) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        (Some(pid), Some(start)) => Ok(Identity {
            pid: pid as u32,
            start,
        }),
        _ => Err(invalid()),
    }
}

fn texts(value: Option<&JsValue>) -> Option<&[JsValue]> {
    match value {
        Some(JsValue::Array(items)) => Some(items),
        _ => None,
    }
}

fn next_trust(value: &JsValue) -> Result<TrustSet, String> {
    let invalid = || "next_trust inválido".to_owned();
    let value = is_object(Some(value)).ok_or_else(invalid)?;
    if let Some(key) = unknown_key(value, &["keys", "revoked"]) {
        return Err(format!("next_trust: campo desconocido {key}"));
    }
    let (Some(keys), Some(revoked)) = (texts(value.get("keys")), texts(value.get("revoked")))
    else {
        return Err(invalid());
    };
    let mut found = TrustSet::default();
    for entry in keys {
        let invalid = || "next_trust: clave inválida".to_owned();
        let entry = is_object(Some(entry)).ok_or_else(invalid)?;
        if let Some(key) = unknown_key(entry, &["id", "ed25519_spki_b64"]) {
            return Err(format!("next_trust.keys: campo desconocido {key}"));
        }
        let id = string_at(entry, "id")
            .filter(|id| is_key_id(id) && !found.keys.iter().any(|key| key.id == *id))
            .ok_or_else(invalid)?;
        let ed25519_spki_b64 = string_at(entry, "ed25519_spki_b64")
            .filter(|key| is_base64(key))
            .ok_or_else(invalid)?;
        found.keys.push(TrustKey {
            id,
            ed25519_spki_b64,
        });
    }
    for id in revoked {
        let id = id
            .as_str_units()
            .map(hub_js::JsString::to_string_lossy)
            .filter(|id| is_key_id(id))
            .ok_or_else(|| "next_trust: revocación inválida".to_owned())?;
        if !found.revoked.contains(&id) {
            found.revoked.push(id);
        }
    }
    Ok(found)
}

impl TrustSet {
    pub fn to_js(&self) -> JsValue {
        let keys = self.keys.iter().map(|key| {
            object([
                ("id", text(&key.id)),
                ("ed25519_spki_b64", text(&key.ed25519_spki_b64)),
            ])
        });
        object([
            ("keys", JsValue::Array(keys.collect())),
            (
                "revoked",
                JsValue::Array(self.revoked.iter().map(|id| text(id)).collect()),
            ),
        ])
    }
}

impl Identity {
    pub fn to_js(&self) -> JsValue {
        object([
            ("pid", JsValue::Number(f64::from(self.pid))),
            ("start", text(&self.start)),
        ])
    }
}

impl Transaction {
    /// Unknown properties are not admitted. The error says what is out of the contract.
    pub fn parse(raw: &JsValue) -> Result<Self, String> {
        let raw = is_object(Some(raw)).ok_or_else(|| "no es un objeto".to_owned())?;
        let known =
            |value: &JsValue, allowed: &[&str], label: &str| match unknown_key(value, allowed) {
                Some(key) => Err(format!("{label}: campo desconocido {key}")),
                None => Ok(()),
            };
        let keys = [
            "schema",
            "transaction_id",
            "phase",
            "from",
            "to",
            "paths",
            "old_app",
            "new_app",
            "watchdog",
            "next_trust",
            "updated_at",
        ];
        known(raw, &keys, "journal")?;
        if raw.get("schema") != Some(&JsValue::Number(1.0)) {
            return Err("schema desconocido".to_owned());
        }
        let id = string_at(raw, "transaction_id")
            .filter(|id| is_transaction_id(id))
            .ok_or_else(|| "transaction_id inválido".to_owned())?;
        let phase = string_at(raw, "phase")
            .and_then(|phase| Phase::of(&phase))
            .ok_or_else(|| "fase desconocida".to_owned())?;
        let (Some(from), Some(to), Some(paths)) = (
            is_object(raw.get("from")),
            is_object(raw.get("to")),
            is_object(raw.get("paths")),
        ) else {
            return Err("from, to o paths inválidos".to_owned());
        };
        known(from, &["version", "digest"], "from")?;
        known(to, &["version", "digest", "size", "auth"], "to")?;
        known(paths, &["installed", "incoming", "runtime_old"], "paths")?;
        let version = |value: &JsValue| string_at(value, "version").filter(|v| is_semver(v));
        let digest = |value: &JsValue| string_at(value, "digest").filter(|d| is_hex64(d));
        let (Some(from_version), Some(from_digest)) = (version(from), digest(from)) else {
            return Err("from inválido".to_owned());
        };
        let auth = match string_at(to, "auth").as_deref() {
            Some("integrity_only") => Some(TrustAuth::IntegrityOnly),
            Some("publisher_authenticated") => Some(TrustAuth::PublisherAuthenticated),
            _ => None,
        };
        let size = integer_at(to, "size").filter(|size| *size > 0.0);
        let (Some(to_version), Some(to_digest), Some(size), Some(auth)) =
            (version(to), digest(to), size, auth)
        else {
            return Err("to inválido".to_owned());
        };
        let path = |key: &str| string_at(paths, key).filter(|path| path.starts_with('/'));
        let (Some(installed), Some(incoming), Some(runtime_old)) =
            (path("installed"), path("incoming"), path("runtime_old"))
        else {
            return Err("rutas inválidas".to_owned());
        };
        let updated_at = string_at(raw, "updated_at")
            .filter(|at| is_iso_utc(at) && hub_js::parse_date(at).is_some())
            .ok_or_else(|| "updated_at inválido".to_owned())?;
        let trust = raw.get("next_trust").map(next_trust).transpose()?;
        if trust.is_some() && auth != TrustAuth::PublisherAuthenticated {
            return Err("next_trust solo con publisher_authenticated".to_owned());
        }
        let old_app = identity(raw.get("old_app"), "old_app")?;
        let optional = |key: &str| match raw.get(key) {
            Some(JsValue::Null) => Ok(None),
            found => identity(found, key).map(Some),
        };
        Ok(Self {
            id,
            phase,
            from: Installed {
                version: from_version,
                digest: from_digest,
            },
            to: Downloaded {
                version: to_version,
                digest: to_digest,
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                size: size as u64,
                auth,
            },
            paths: Paths {
                installed,
                incoming,
                runtime_old,
            },
            old_app,
            new_app: optional("new_app")?,
            watchdog: optional("watchdog")?,
            next_trust: trust,
            updated_at,
        })
    }

    pub fn to_js(&self) -> JsValue {
        let identity =
            |found: &Option<Identity>| found.as_ref().map_or(JsValue::Null, Identity::to_js);
        #[allow(clippy::cast_precision_loss)]
        let size = self.to.size as f64;
        let mut entries = vec![
            ("schema", JsValue::Number(1.0)),
            ("transaction_id", text(&self.id)),
            ("phase", text(self.phase.name())),
            (
                "from",
                object([
                    ("version", text(&self.from.version)),
                    ("digest", text(&self.from.digest)),
                ]),
            ),
            (
                "to",
                object([
                    ("version", text(&self.to.version)),
                    ("digest", text(&self.to.digest)),
                    ("size", JsValue::Number(size)),
                    ("auth", text(self.to.auth.name())),
                ]),
            ),
            (
                "paths",
                object([
                    ("installed", text(&self.paths.installed)),
                    ("incoming", text(&self.paths.incoming)),
                    ("runtime_old", text(&self.paths.runtime_old)),
                ]),
            ),
            ("old_app", self.old_app.to_js()),
            ("new_app", identity(&self.new_app)),
            ("watchdog", identity(&self.watchdog)),
        ];
        if let Some(trust) = &self.next_trust {
            entries.push(("next_trust", trust.to_js()));
        }
        entries.push(("updated_at", text(&self.updated_at)));
        JsValue::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }

    /// The paths have exactly the expected layout before anything is removed or exchanged.
    pub fn validate_layout(&self, state_dir: &str) -> Result<(), String> {
        let Paths {
            installed,
            incoming,
            runtime_old,
        } = &self.paths;
        let clean = |path: &str| {
            let whole = joined(&[path]);
            let normal = path == whole || (path.ends_with('/') && path == format!("{whole}/"));
            normal && !path.split('/').any(|part| part == "..")
        };
        if ![installed, incoming, runtime_old]
            .into_iter()
            .all(|path| clean(path))
        {
            return Err("ruta sin normalizar".to_owned());
        }
        if !base_name(installed).ends_with(".app") {
            return Err("installed no es un .app".to_owned());
        }
        if *incoming != incoming_path(installed, &self.id) {
            return Err("incoming no corresponde a la transacción".to_owned());
        }
        let expected = joined(&[
            state_dir,
            "runtime",
            "versions",
            &self.from.version,
            base_name(installed),
        ]);
        if *runtime_old != expected {
            return Err("runtime_old no corresponde a la versión anterior".to_owned());
        }
        Ok(())
    }

    /// The watchdog of 0.15 cannot take back an update that migrated the memory.
    pub fn crosses_memory_upgrade(&self) -> bool {
        self.from.version.starts_with("0.15.") && !self.to.version.starts_with("0.")
    }
}

/// What failed after it was installed. Without digest, as migrated from the old lists, it blocks
/// the version whatever the artifact is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blacklisted {
    pub version: String,
    pub digest: Option<String>,
}

impl Blacklisted {
    pub fn to_js(&self) -> JsValue {
        object([
            ("version", text(&self.version)),
            ("digest", self.digest.as_deref().map_or(JsValue::Null, text)),
        ])
    }
}

/// What is known of the artifact of a candidate.
#[derive(Clone, Copy, Debug)]
pub enum Artifact<'a> {
    /// Any entry of the version blocks.
    Any,
    /// Not resolved yet: only the entries without digest block.
    Unresolved,
    Digest(&'a str),
}

/// `None` for any other shape: whoever asks takes the state as unreadable and leaves it.
pub fn parse_blacklist(value: Option<&JsValue>) -> Option<Vec<Blacklisted>> {
    let Some(value) = value else {
        return Some(Vec::new());
    };
    let JsValue::Array(items) = value else {
        return None;
    };
    items
        .iter()
        .map(|item| {
            if let Some(old) = item.as_str_units().map(hub_js::JsString::to_string_lossy) {
                return is_semver(&old).then_some(Blacklisted {
                    version: old,
                    digest: None,
                });
            }
            let item = is_object(Some(item))?;
            if unknown_key(item, &["version", "digest"]).is_some() {
                return None;
            }
            let version = string_at(item, "version").filter(|version| is_semver(version))?;
            let digest = match item.get("digest") {
                Some(JsValue::Null) => None,
                _ => Some(string_at(item, "digest").filter(|digest| is_hex64(digest))?),
            };
            Some(Blacklisted { version, digest })
        })
        .collect()
}

pub fn blocked(entries: &[Blacklisted], version: &str, artifact: Artifact<'_>) -> bool {
    entries.iter().any(|entry| {
        entry.version == version
            && match (&entry.digest, artifact) {
                (None, _) | (_, Artifact::Any) => true,
                (Some(_), Artifact::Unresolved) => false,
                (Some(digest), Artifact::Digest(found)) => digest == found,
            }
    })
}

/// `started-<id>.json`: written by the app that started, the new one or the restored one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Started {
    pub id: String,
    pub version: String,
    pub app: Identity,
}

/// `healthy-<id>.json`: the new version confirms core, daemon and session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Healthy {
    pub id: String,
    pub version: String,
    pub at: String,
}

fn marker_head(raw: &JsValue, keys: &[&str]) -> Option<(String, String)> {
    let raw = is_object(Some(raw))?;
    if unknown_key(raw, keys).is_some() {
        return None;
    }
    let id = string_at(raw, "transaction_id").filter(|id| is_transaction_id(id))?;
    let version = string_at(raw, "version").filter(|version| is_semver(version))?;
    Some((id, version))
}

impl Started {
    pub fn parse(raw: &JsValue) -> Option<Self> {
        let (id, version) = marker_head(raw, &["transaction_id", "version", "pid", "start"])?;
        let pid = integer_at(raw, "pid").filter(|pid| *pid > 1.0 && *pid <= f64::from(u32::MAX))?;
        let start = string_at(raw, "start").filter(|start| !start.is_empty())?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let app = Identity {
            pid: pid as u32,
            start,
        };
        Some(Self { id, version, app })
    }

    pub fn to_js(&self) -> JsValue {
        object([
            ("transaction_id", text(&self.id)),
            ("version", text(&self.version)),
            ("pid", JsValue::Number(f64::from(self.app.pid))),
            ("start", text(&self.app.start)),
        ])
    }
}

impl Healthy {
    pub fn parse(raw: &JsValue) -> Option<Self> {
        let (id, version) = marker_head(raw, &["transaction_id", "version", "at"])?;
        let at = string_at(raw, "at").filter(|at| is_iso_utc(at))?;
        Some(Self { id, version, at })
    }

    pub fn to_js(&self) -> JsValue {
        object([
            ("transaction_id", text(&self.id)),
            ("version", text(&self.version)),
            ("at", text(&self.at)),
        ])
    }
}
