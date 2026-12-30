//! What an upgrade records, so that the next start knows what was done and what is left.

use std::fs;
use std::path::Path;

use hub_js::{JsValue, parse, stringify};

use super::files::{COMPONENTS, fail, look, stamp};
use crate::log::At;
use crate::paths::{MEMORY_FILE, sibling};
use crate::snapshot::{ProvisionalBackup, is_snapshot_id, now};
use crate::{Result, durable};

pub(super) const TEMPORARY: &str = ".upgrade-receipt-";
const NAME: &str = ".upgrade-v1.json";
const LARGEST: u64 = 1024 * 1024;

pub(super) fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

pub(super) fn object<const N: usize>(fields: [(&str, JsValue); N]) -> JsValue {
    let fields = fields.into_iter();
    JsValue::Object(fields.map(|(name, value)| (name.into(), value)).collect())
}

fn string(value: Option<&JsValue>) -> Option<String> {
    match value? {
        JsValue::String(text) => Some(text.to_string_lossy()),
        _ => None,
    }
}

fn items(value: Option<&JsValue>) -> Option<&[JsValue]> {
    match value? {
        JsValue::Array(items) => Some(items),
        _ => None,
    }
}

/// A database that lost its name to a new one, and the stamps of its parts then.
#[derive(Clone)]
pub(super) struct Archive {
    pub name: String,
    pub stamps: [Option<String>; 3],
}

impl Archive {
    /// A free name for the database that has the name now.
    pub fn plan(target: &Path) -> Result<Self> {
        super::files::origin(target)?;
        let [own, log, shared] = COMPONENTS;
        let part = |suffix| stamp(&sibling(target, suffix));
        Ok(Self {
            name: format!(
                "memory-abandoned-{}-{}.sqlite",
                now().replace(':', "-"),
                uuid::Uuid::new_v4()
            ),
            stamps: [part(own)?, part(log)?, part(shared)?],
        })
    }

    fn read(value: &JsValue) -> Option<Self> {
        let name = string(value.get("name"))?;
        let middle = name
            .strip_prefix("memory-abandoned-")?
            .strip_suffix(".sqlite")?;
        let (at, id) = middle.split_at_checked(middle.len().checked_sub(36)?)?;
        let at = at.strip_suffix('-')?;
        let of_date = |byte| matches!(byte, b'0'..=b'9' | b'T' | b'Z' | b'.' | b'-');
        if at.is_empty() || !at.bytes().all(of_date) || !is_snapshot_id(id) {
            return None;
        }
        let [own, log, shared] = items(value.get("stamps"))? else {
            return None;
        };
        let stamps = [own, log, shared].map(|stamp| string(Some(stamp)));
        stamps[0].is_some().then_some(Self { name, stamps })
    }

    fn value(&self) -> JsValue {
        let stamps = self.stamps.iter();
        let stamps = stamps.map(|stamp| stamp.as_deref().map_or(JsValue::Null, text));
        object([
            ("name", text(&self.name)),
            ("stamps", JsValue::Array(stamps.collect())),
        ])
    }
}

/// A backup of an attempt that did not take effect, and the attempt it came after.
#[derive(Clone)]
pub(super) struct Deferred {
    pub backup: ProvisionalBackup,
    pub parent: String,
}

fn provisional(value: &JsValue) -> Option<ProvisionalBackup> {
    let id = |name| string(value.get(name)).filter(|id| is_snapshot_id(id));
    Some(ProvisionalBackup {
        id: id("id")?,
        generation: id("generation")?,
        identity: string(value.get("identity"))?,
    })
}

fn deferred(value: &JsValue) -> Option<Deferred> {
    Some(Deferred {
        backup: provisional(value)?,
        parent: string(value.get("parent")).filter(|id| is_snapshot_id(id))?,
    })
}

impl Deferred {
    fn value(&self) -> JsValue {
        object([
            ("id", text(&self.backup.id)),
            ("generation", text(&self.backup.generation)),
            ("identity", text(&self.backup.identity)),
            ("parent", text(&self.parent)),
        ])
    }
}

/// The recorded value, with the fields this version does not know too.
#[derive(Clone)]
pub(super) struct Receipt(JsValue);

impl Receipt {
    pub fn new(attempt: &str, source: &str, sealed: &str, backup: &str) -> Self {
        Self(object([
            ("attempt", text(attempt)),
            ("source", text(source)),
            ("sealed", text(sealed)),
            ("backup", text(backup)),
        ]))
    }

    pub fn read(directory: &Path) -> Result<Option<Self>> {
        let invalid = || fail("upgrade_receipt_invalid");
        let file = directory.join(NAME);
        let Some(entry) = look(&file)? else {
            return Ok(None);
        };
        if !entry.is_single_file() || entry.size() > LARGEST {
            return Err(invalid());
        }
        let content = fs::read(&file).at(&file)?;
        let value = std::str::from_utf8(&content).ok();
        let receipt = value
            .and_then(|value| parse(value).ok())
            .map(Self)
            .ok_or_else(invalid)?;
        let known = |name| receipt.text(name).is_some_and(|id| is_snapshot_id(&id));
        let list = |name: &str, valid: &dyn Fn(&JsValue) -> bool| match receipt.0.get(name) {
            None => true,
            value => items(value).is_some_and(|items| items.iter().all(valid)),
        };
        let valid = known("attempt")
            && known("backup")
            && receipt.text("source").is_some()
            && receipt.text("sealed").is_some()
            && list("deferred_backups", &|value| deferred(value).is_some())
            && list("abandoned", &|value| Archive::read(value).is_some());
        valid.then_some(Some(receipt)).ok_or_else(invalid)
    }

    pub fn exists(directory: &Path) -> Result<bool> {
        super::files::is_there(&directory.join(NAME))
    }

    pub fn is_same(&self, other: &Self) -> bool {
        stringify(&self.0) == stringify(&other.0)
    }

    /// Refuses when what is recorded is not `expected`.
    pub fn check(directory: &Path, expected: Option<&Self>) -> Result<()> {
        let current = Self::read(directory)?;
        let same = match (&current, expected) {
            (None, None) => true,
            (Some(_), None) => return Err(fail("upgrade_receipt_exists")),
            (Some(current), Some(expected)) => current.is_same(expected),
            (None, Some(_)) => false,
        };
        same.then_some(())
            .ok_or_else(|| fail("upgrade_receipt_changed"))
    }

    /// Replaces `expected` by this one, in one step.
    pub fn persist(&self, directory: &Path, expected: Option<&Self>) -> Result<()> {
        use std::io::Write;
        let temporary = directory.join(format!("{TEMPORARY}{}", uuid::Uuid::new_v4()));
        let mut file = durable::create_new(&temporary).at(&temporary)?;
        let written = file
            .write_all(stringify(&self.0).as_bytes())
            .and_then(|()| file.sync_all())
            .at(&temporary);
        drop(file);
        let replaced = written
            .and_then(|()| Self::check(directory, expected))
            .and_then(|()| durable::rename(&temporary, &directory.join(NAME)).at(&temporary));
        if replaced.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        replaced?;
        durable::sync_directory(directory)
    }

    pub fn text(&self, name: &str) -> Option<String> {
        string(self.0.get(name)).filter(|text| !text.is_empty())
    }

    /// A field that is always there in a receipt that was read.
    fn needed(&self, name: &str) -> String {
        self.text(name).unwrap_or_default()
    }

    pub fn attempt(&self) -> String {
        self.needed("attempt")
    }

    pub fn source(&self) -> String {
        self.needed("source")
    }

    pub fn sealed(&self) -> String {
        self.needed("sealed")
    }

    pub fn backup(&self) -> String {
        self.needed("backup")
    }

    pub fn is(&self, name: &str) -> bool {
        self.0.get(name) == Some(&JsValue::Bool(true))
    }

    pub fn get(&self, name: &str) -> Option<&JsValue> {
        self.0.get(name)
    }

    pub fn with(mut self, name: &str, value: JsValue) -> Self {
        crate::snapshot::put(&mut self.0, name, value);
        self
    }

    pub fn without<const N: usize>(mut self, names: [&str; N]) -> Self {
        if let JsValue::Object(fields) = &mut self.0 {
            fields.retain(|(name, _)| !names.iter().any(|other| *name == (*other).into()));
        }
        self
    }

    pub fn abandoned(&self) -> Vec<Archive> {
        let archives = items(self.0.get("abandoned")).unwrap_or_default();
        archives.iter().filter_map(Archive::read).collect()
    }

    pub fn with_abandoned(self, archives: &[Archive]) -> Self {
        let archives = archives.iter().map(Archive::value).collect();
        self.with("abandoned", JsValue::Array(archives))
    }

    /// The backups that are left to discard. That of the last attempt comes after the one that is
    /// published.
    pub fn deferred(&self) -> Vec<Deferred> {
        let earlier = items(self.0.get("deferred_backups")).unwrap_or_default();
        let last = self.0.get("provisional").and_then(provisional);
        let last = last.map(|backup| Deferred {
            backup,
            parent: self.attempt(),
        });
        earlier.iter().filter_map(deferred).chain(last).collect()
    }

    pub fn with_deferred(self, backups: &[Deferred]) -> Self {
        let backups = backups.iter().map(Deferred::value).collect();
        self.with("deferred_backups", JsValue::Array(backups))
    }

    pub fn with_provisional(self, backup: &ProvisionalBackup) -> Self {
        let value = object([
            ("id", text(&backup.id)),
            ("generation", text(&backup.generation)),
            ("identity", text(&backup.identity)),
        ]);
        self.with("provisional", value)
    }

    pub fn published(self) -> Self {
        self.without(["replacing"])
            .with("published", JsValue::Bool(true))
            .with("published_at", text(&now()))
    }

    /// Whether a file is the database this one published. What is written to it later changes
    /// neither its place nor its creation.
    pub fn published_as(&self, identity: Option<&str>) -> bool {
        let place = identity.and_then(|identity| {
            let mut parts = identity.splitn(3, '/');
            Some(format!("{}/{}/", parts.next()?, parts.next()?))
        });
        self.is("published")
            && !self.is("replacing")
            && place.is_some_and(|place| self.sealed().starts_with(&place))
    }

    pub fn is_active(&self, directory: &Path) -> Result<bool> {
        let entry = look(&directory.join(MEMORY_FILE))?;
        Ok(entry.is_some_and(|entry| {
            entry.is_single_file() && entry.size() > 0 && self.published_as(Some(&entry.place()))
        }))
    }
}
