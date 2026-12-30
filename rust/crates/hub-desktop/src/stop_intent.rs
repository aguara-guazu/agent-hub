//! `stop-intent.ts`: what survives a restart of the desktop about a coordinated stop
//! (`update/stop-intent.json`). It keeps the `source_id` the stop was asked with, the transaction
//! of an update that the new core has to admit, and the wait after a stop without commit.

use hub_js::JsValue;
use uuid::Uuid;

use crate::BoxFuture;
use crate::hub_stop::{Outcome, Reason, StopState, StopView};

/// Least time between a stop of an update without commit and the next one.
pub const STOP_COOLDOWN_MS: i64 = 30 * 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Dmg,
    Nsis,
    AppImage,
}

impl Strategy {
    pub fn name(self) -> &'static str {
        match self {
            Self::Dmg => "dmg",
            Self::Nsis => "nsis",
            Self::AppImage => "appimage",
        }
    }

    fn of(name: &str) -> Option<Self> {
        [Self::Dmg, Self::Nsis, Self::AppImage]
            .into_iter()
            .find(|strategy| strategy.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopIntent {
    pub source_id: String,
    pub reason: Reason,
    pub strategy: Option<Strategy>,
    /// Only in updates: the transaction that the new core admits when it starts.
    pub transaction_id: Option<String>,
    pub target_version: Option<String>,
    pub stop_id: Option<String>,
    /// Only NSIS: the installer failed after the commit and this version was started again.
    pub recovery_version: Option<String>,
    /// The stop ended without commit: the next attempt waits until this time (ISO 8601).
    pub cooldown_until: Option<String>,
}

const KEYS: [&str; 9] = [
    "schema",
    "source_id",
    "reason",
    "strategy",
    "transaction_id",
    "target_version",
    "stop_id",
    "cooldown_until",
    "recovery_version",
];

impl StopIntent {
    pub fn new(source_id: String, reason: Reason) -> Self {
        Self {
            source_id,
            reason,
            strategy: None,
            transaction_id: None,
            target_version: None,
            stop_id: None,
            recovery_version: None,
            cooldown_until: None,
        }
    }

    /// Strict: an unknown key or a value out of shape invalidates the whole file.
    pub fn parse(value: &JsValue) -> Option<Self> {
        let JsValue::Object(entries) = value else {
            return None;
        };
        let known = |key: &str| KEYS.contains(&key);
        if !entries
            .iter()
            .all(|(key, _)| key.to_utf8().is_some_and(|key| known(&key)))
        {
            return None;
        }
        let text = |key: &str| Some(value.get(key)?.as_str_units()?.to_string_lossy());
        // Present means valid.
        let optional = |key: &str, valid: &dyn Fn(&str) -> bool| match value.get(key) {
            None => Some(None),
            Some(_) => text(key).filter(|found| valid(found)).map(Some),
        };
        if value.get("schema") != Some(&JsValue::Number(1.0)) {
            return None;
        }
        let source_id = text("source_id").filter(|id| is_uuid(id))?;
        let reason = Reason::of(&text("reason")?)?;
        let strategy = match value.get("strategy") {
            None => None,
            Some(_) => Some(Strategy::of(&text("strategy")?)?),
        };
        let intent = Self {
            source_id,
            reason,
            strategy,
            transaction_id: optional("transaction_id", &is_safe_id)?,
            stop_id: optional("stop_id", &is_safe_id)?,
            target_version: optional("target_version", &is_safe_id)?,
            cooldown_until: optional("cooldown_until", &|at| hub_js::parse_date(at).is_some())?,
            recovery_version: optional("recovery_version", &is_safe_id)?,
        };
        let recovers = intent.recovery_version.is_some();
        if recovers && (reason != Reason::Update || strategy != Some(Strategy::Nsis)) {
            return None;
        }
        let present = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.is_empty());
        match reason {
            Reason::Update
                if !present(&intent.transaction_id)
                    || !present(&intent.target_version)
                    || strategy.is_none() =>
            {
                None
            }
            Reason::Quit
                if intent.transaction_id.is_some()
                    || intent.target_version.is_some()
                    || intent.cooldown_until.is_some() =>
            {
                None
            }
            _ => Some(intent),
        }
    }

    pub fn to_js(&self) -> JsValue {
        let text = |value: &str| JsValue::String(value.into());
        let mut entries = vec![
            ("schema".into(), JsValue::Number(1.0)),
            ("source_id".into(), text(&self.source_id)),
            ("reason".into(), text(self.reason.name())),
        ];
        let optional = [
            ("strategy", self.strategy.map(Strategy::name)),
            ("transaction_id", self.transaction_id.as_deref()),
            ("target_version", self.target_version.as_deref()),
            ("stop_id", self.stop_id.as_deref()),
            ("recovery_version", self.recovery_version.as_deref()),
            ("cooldown_until", self.cooldown_until.as_deref()),
        ];
        entries.extend(
            optional
                .into_iter()
                .filter_map(|(key, value)| Some((key.into(), text(value?)))),
        );
        JsValue::Object(entries)
    }

    /// Until when, in milliseconds of the epoch, no other stop of an update is asked; or zero.
    pub fn cooldown_until_ms(&self) -> i64 {
        let at = self.cooldown_until.as_deref();
        at.and_then(hub_js::parse_date).unwrap_or(0)
    }

    /// Whether this version may open the core of the applied update.
    pub fn opens_core(&self, running: &str) -> bool {
        self.reason == Reason::Update
            && self
                .transaction_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
            && (self.target_version.as_deref() == Some(running)
                || (self.strategy == Some(Strategy::Nsis)
                    && self.recovery_version.as_deref() == Some(running)))
    }

    /// Marks that the NSIS installer failed and that `running` has to admit the transaction.
    pub fn with_installer_failure(mut self, running: &str) -> Self {
        if self.reason == Reason::Update && self.strategy == Some(Strategy::Nsis) {
            self.recovery_version = Some(running.to_owned());
        }
        self
    }
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn is_safe_id(text: &str) -> bool {
    (1..=100).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// What an attempt of stop is for.
#[derive(Clone, Copy, Debug)]
pub struct Wanted<'a> {
    pub reason: Reason,
    pub strategy: Option<Strategy>,
    pub transaction_id: Option<&'a str>,
    pub target_version: Option<&'a str>,
}

impl Wanted<'_> {
    /// Whether the attempt goes on with the same `source_id`: the stored one did not end and
    /// describes the same.
    pub fn continues(&self, intent: &StopIntent) -> bool {
        intent.cooldown_until.as_deref().is_none_or(str::is_empty)
            && intent.reason == self.reason
            && intent.strategy == self.strategy
            && intent.transaction_id.as_deref() == self.transaction_id
            && intent.target_version.as_deref() == self.target_version
    }
}

/// The least that the atomic operations need from the store of the updater.
pub trait Store: Send + Sync {
    fn read(&self) -> Option<StopIntent>;
    fn write(&self, intent: &StopIntent) -> Result<(), String>;
    fn clear(&self) -> Result<(), String>;
}

/// The intent of this attempt. A new one is stored before the stop is asked for.
pub fn attempt(store: &dyn Store, wanted: Wanted<'_>) -> Result<StopIntent, String> {
    if let Some(stored) = store.read().filter(|stored| wanted.continues(stored)) {
        return Ok(stored);
    }
    let mut intent = StopIntent::new(Uuid::new_v4().to_string(), wanted.reason);
    intent.strategy = wanted.strategy;
    intent.transaction_id = wanted.transaction_id.map(str::to_owned);
    intent.target_version = wanted.target_version.map(str::to_owned);
    store.write(&intent)?;
    Ok(intent)
}

/// Wait after a stop without commit. A `postponed` one carries the time of the backend.
pub fn cooldown_after(outcome: &Outcome, now_ms: i64) -> Option<String> {
    let backend = match outcome {
        Outcome::Postponed(view) => view.retry_not_before.as_deref(),
        _ => None,
    };
    let at = backend
        .and_then(hub_js::parse_date)
        .filter(|at| *at > now_ms);
    hub_js::iso_string(at.unwrap_or(now_ms + STOP_COOLDOWN_MS))
}

/// The transaction that a core just started has to admit, or an empty text.
pub fn startup_transaction(intent: Option<&StopIntent>, journal_id: &str, running: &str) -> String {
    let Some(intent) = intent else {
        return journal_id.to_owned();
    };
    if !intent.opens_core(running) {
        return String::new();
    }
    let id = intent.transaction_id.as_deref().unwrap_or_default();
    match intent.strategy {
        Some(Strategy::Dmg) if journal_id != id => String::new(),
        _ => id.to_owned(),
    }
}

/// The intent of an applied update rebuilt from the active stop of the backend, only when it
/// matches what runs. On macOS the journal rules and nothing is rebuilt.
pub fn from_active_stop(view: Option<&StopView>, running: &str) -> Option<StopIntent> {
    let view = view?;
    if view.reason != Reason::Update
        || view.state != StopState::Applied
        || view.target_version.as_deref() != Some(running)
    {
        return None;
    }
    let strategy = match std::env::consts::OS {
        "windows" => Strategy::Nsis,
        "linux" => Strategy::AppImage,
        _ => return None,
    };
    let mut intent = StopIntent::new(view.source_id.clone(), Reason::Update);
    intent.strategy = Some(strategy);
    intent.transaction_id = Some(view.transaction_id.clone()?);
    intent.target_version = view.target_version.clone();
    intent.stop_id = Some(view.stop_id.clone());
    StopIntent::parse(&intent.to_js())
}

/// Stores `recovery_version` in the NSIS intent of that transaction and checks that it was kept.
pub fn mark_installer_recovery(
    store: &dyn Store,
    transaction_id: &str,
    version: &str,
    log: &dyn Fn(&str),
) -> bool {
    for _ in 0..3 {
        let Some(intent) = store.read().filter(|intent| {
            intent.reason == Reason::Update
                && intent.strategy == Some(Strategy::Nsis)
                && intent.transaction_id.as_deref() == Some(transaction_id)
        }) else {
            return false;
        };
        match store.write(&intent.with_installer_failure(version)) {
            Ok(()) => {
                let kept = store.read().and_then(|intent| intent.recovery_version);
                if kept.as_deref() == Some(version) {
                    return true;
                }
            }
            Err(error) => log(&format!("[updater] marca de recuperación: {error}")),
        }
    }
    false
}

/// Removes the intent only if it is still the one that was admitted: another may have been stored
/// while waiting.
pub fn clear_if_same(store: &dyn Store, admitted: &StopIntent) -> Result<bool, String> {
    let same = store.read().is_some_and(|current| {
        current.source_id == admitted.source_id && current.transaction_id == admitted.transaction_id
    });
    if same {
        store.clear()?;
    }
    Ok(same)
}

/// Last step before the commit of an NSIS update: the installer is checked again and the recovery
/// of this version is marked while the stop can still be cancelled.
pub async fn nsis_before_commit(
    revalidate: BoxFuture<'_, Result<(), String>>,
    store: &dyn Store,
    transaction_id: &str,
    version: &str,
    log: &(dyn Fn(&str) + Send + Sync),
) -> Result<(), String> {
    revalidate.await?;
    if mark_installer_recovery(store, transaction_id, version, &log) {
        Ok(())
    } else {
        Err("recovery_not_marked".to_owned())
    }
}
