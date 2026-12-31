//! `update-state.ts`: the persistent state of the updater under `<state>/update`.
//!
//! `state.json` keeps the highest version ever installed, the blacklist, the preference, whether a
//! signature is mandatory and the adopted keys. Every write is a temporary file, flush, rename and
//! flush of the folder.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use hub_js::JsValue;

use super::contract::{
    Artifact, Blacklisted, Phase, Transaction, TrustSet, blocked, object, parse_blacklist, semver,
    string_at, text,
};
use super::journal::{self, Journal};
use super::trust::parse_trust_set;
use crate::Error;
use crate::stop_intent::{self, StopIntent};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    /// The highest version that this machine installed; a download never goes below it.
    pub max_installed: String,
    pub blacklist: Vec<Blacklisted>,
    /// The switch of Settings, on by default.
    pub enabled: bool,
    /// Once a version with keys was healthy, nothing without a valid signature is applied.
    pub require_signature: bool,
    /// The set adopted after a rotation.
    pub trust: Option<TrustSet>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            max_installed: "0.0.0".to_owned(),
            blacklist: Vec::new(),
            enabled: true,
            require_signature: false,
            trust: None,
        }
    }
}

impl State {
    fn parse(value: &JsValue) -> Option<Self> {
        if !matches!(value, JsValue::Object(_)) {
            return None;
        }
        let trust = match value.get("trust") {
            None | Some(JsValue::Null) => None,
            Some(found) => Some(parse_trust_set(found, false, false)?),
        };
        let flag = |key: &str| match value.get(key) {
            Some(JsValue::Bool(flag)) => Some(*flag),
            _ => None,
        };
        Some(Self {
            max_installed: string_at(value, "maxInstalled")
                .filter(|version| semver(version).is_some())?,
            blacklist: parse_blacklist(value.get("blacklist"))?,
            enabled: flag("enabled")?,
            require_signature: flag("requireSignature")?,
            trust,
        })
    }

    fn to_js(&self) -> JsValue {
        let blacklist = self.blacklist.iter().map(Blacklisted::to_js);
        object([
            ("maxInstalled", text(&self.max_installed)),
            ("blacklist", JsValue::Array(blacklist.collect())),
            ("enabled", JsValue::Bool(self.enabled)),
            ("requireSignature", JsValue::Bool(self.require_signature)),
            (
                "trust",
                self.trust.as_ref().map_or(JsValue::Null, TrustSet::to_js),
            ),
        ])
    }
}

/// What `stop-intent.json` holds, telling apart a missing file from a damaged one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredIntent {
    Missing,
    Corrupt,
    Found(StopIntent),
}

/// `compareVersions`: `None` when either is not a canonical version, with or without `v`.
pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    let parse = |version: &str| semver(version.strip_prefix('v').unwrap_or(version));
    Some(parse(a)?.cmp(&parse(b)?))
}

#[derive(Clone, Debug)]
pub struct Store {
    pub dir: PathBuf,
    /// Held from the read to the write of `state.json`, by every clone: two writers of this
    /// process would share the temporary file and drop each other's change.
    changing: Arc<Mutex<()>>,
}

impl Store {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("update"),
            changing: Arc::default(),
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn ensure(&self) -> io::Result<()> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&self.dir)
    }

    /// Without a file, the initial values. An unreadable or invalid one is an error: falling back
    /// would lose the mandatory signature, the blacklist and the highest version.
    pub fn read(&self) -> Result<State, Error> {
        let raw = match fs::read(self.file("state.json")) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(State::default()),
            Err(_) => return Err(Error::UpdateStateCorrupt),
        };
        hub_js::parse(&String::from_utf8_lossy(&raw))
            .ok()
            .and_then(|value| State::parse(&value))
            .ok_or(Error::UpdateStateCorrupt)
    }

    fn write(&self, state: &State) -> Result<(), Error> {
        self.ensure()?;
        let path = self.file("state.json");
        let temp = self.file(&format!("state.json.{}.tmp", std::process::id()));
        journal::write_through(&path, &temp, &state.to_js())?;
        Ok(())
    }

    fn hold(&self) -> MutexGuard<'_, ()> {
        crate::lock(&self.changing)
    }

    fn change(&self, change: impl FnOnce(&mut State)) -> Result<(), Error> {
        let _changing = self.hold();
        let mut state = self.read()?;
        change(&mut state);
        self.write(&state)
    }

    /// Records the running version as the highest installed one if it is above the stored one.
    pub fn note_installed(&self, version: &str) -> Result<(), Error> {
        let _changing = self.hold();
        let state = self.read()?;
        let order = compare_versions(version, &state.max_installed)
            .ok_or_else(|| Error::Update(format!("versión inválida: {version}")))?;
        if order == Ordering::Greater {
            self.write(&State {
                max_installed: version.to_owned(),
                ..state
            })?;
        }
        Ok(())
    }

    /// A version already installed, or older than the highest one, is never downloaded; the
    /// blacklist blocks by version, or by version and artifact when the digest is known.
    pub fn allows(
        &self,
        candidate: &str,
        current: &str,
        artifact: Artifact<'_>,
    ) -> Result<bool, Error> {
        let pending = journal::merge_sidecars(&self.dir)?;
        let state = self.read()?;
        let above = |other: &str| {
            semver(candidate)
                .zip(semver(other))
                .is_some_and(|(candidate, other)| candidate > other)
        };
        Ok(above(current)
            && above(&state.max_installed)
            && !blocked(&state.blacklist, candidate, artifact)
            && !blocked(&pending, candidate, artifact))
    }

    pub fn is_enabled(&self) -> Result<bool, Error> {
        Ok(self.read()?.enabled)
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), Error> {
        self.change(|state| state.enabled = enabled)
    }

    /// Makes the signature mandatory, for good.
    pub fn require_signature(&self) -> Result<(), Error> {
        let _changing = self.hold();
        let state = self.read()?;
        if state.require_signature {
            return Ok(());
        }
        self.write(&State {
            require_signature: true,
            ..state
        })
    }

    pub fn adopt_trust(&self, trust: TrustSet) -> Result<(), Error> {
        self.change(|state| state.trust = Some(trust))
    }

    pub fn read_stop_intent(&self) -> StoredIntent {
        match journal::read_json(&self.file("stop-intent.json")) {
            Err(unread) if unread.missing => StoredIntent::Missing,
            Err(_) => StoredIntent::Corrupt,
            Ok(value) => {
                StopIntent::parse(&value).map_or(StoredIntent::Corrupt, StoredIntent::Found)
            }
        }
    }

    pub fn write_stop_intent(&self, intent: &StopIntent) -> Result<(), Error> {
        let value = intent.to_js();
        if StopIntent::parse(&value).is_none() {
            return Err(Error::Update(
                "la intención de parada no cumple el esquema".to_owned(),
            ));
        }
        self.ensure()?;
        journal::write_json_durable(&self.file("stop-intent.json"), &value)?;
        Ok(())
    }

    pub fn clear_stop_intent(&self) -> Result<(), Error> {
        journal::remove_durable(&self.file("stop-intent.json"))?;
        Ok(())
    }

    /// Records the first `staged` of an update. It only replaces a missing journal or one still in
    /// `staged`: a damaged or more advanced one is never overwritten.
    pub fn stage_transaction(&self, transaction: &Transaction) -> Result<(), Error> {
        let checked = Transaction::parse(&transaction.to_js()).map_err(Error::Update)?;
        let state_dir = journal::parent(&self.dir).to_string_lossy();
        checked.validate_layout(&state_dir).map_err(Error::Update)?;
        match journal::read_transaction(&self.dir) {
            Journal::Corrupt(_) => {
                return Err(Error::Update(
                    "el journal de la actualización está dañado; no se sobrescribe".to_owned(),
                ));
            }
            Journal::Found(current) if current.phase != Phase::Staged => {
                return Err(Error::Update("hay otra actualización en curso".to_owned()));
            }
            _ => {}
        }
        self.ensure()?;
        journal::write_json_durable(&journal::journal_file(&self.dir), &checked.to_js())?;
        Ok(())
    }
}

impl stop_intent::Store for Store {
    fn read(&self) -> Option<StopIntent> {
        match self.read_stop_intent() {
            StoredIntent::Found(intent) => Some(intent),
            _ => None,
        }
    }

    fn write(&self, intent: &StopIntent) -> Result<(), String> {
        self.write_stop_intent(intent)
            .map_err(|error| error.to_string())
    }

    fn clear(&self) -> Result<(), String> {
        self.clear_stop_intent().map_err(|error| error.to_string())
    }
}
