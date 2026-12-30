//! `~/.agenthub/managed.json`: what the hub wrote on this machine. A second file, ignored by
//! 1.0.x, keeps the digests of the writes in course, so that what a cut process left behind is
//! still recognised as of the hub.

use std::collections::BTreeMap;
use std::io;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use hub_js::pretty;
use hub_js::{JsString, JsValue};

use super::files::{self, hub_dir};
use super::region::{Region, region_digest};
use crate::js::{coerce, number, object, text};

const MANIFEST_VERSION: u64 = 1;

pub fn manifest_path(home: &Path) -> PathBuf {
    hub_dir(home).join("managed.json")
}

fn pending_path(home: &Path) -> PathBuf {
    hub_dir(home).join("pending.json")
}

/// An unreadable manifest counts as empty: the worse outcome would be deleting by mistake.
fn entries(path: &Path, key: Option<&str>) -> Vec<(String, JsValue)> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);
    let Ok(parsed) = hub_js::parse(content) else {
        return Vec::new();
    };
    let found = match key {
        Some(key) => parsed.get(key),
        None => Some(&parsed),
    };
    match found {
        Some(JsValue::Object(entries)) => entries
            .iter()
            .map(|(key, value)| (key.to_string_lossy(), value.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

fn write(path: &Path, value: &JsValue) -> io::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(directory)?;
    files::set_mode(directory, 0o700)?;
    let content = pretty(value) + "\n";
    files::replace(path, content.as_bytes(), 0o600, || true).map(|_| ())
}

/// Properties in the order of the default `Array.prototype.sort`.
fn sorted(mut entries: Vec<(JsString, JsValue)>) -> JsValue {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    JsValue::Object(entries)
}

#[derive(Debug, Default)]
pub struct Manifest {
    pub home: PathBuf,
    /// Digest of each managed region, by manifest key.
    pub files: BTreeMap<String, String>,
    /// Slugs the hub put under each skills root.
    pub skills: BTreeMap<String, Vec<String>>,
    pending: BTreeMap<String, String>,
}

impl Manifest {
    pub fn load(home: &Path) -> Self {
        let path = manifest_path(home);
        let files = entries(&path, Some("files"))
            .into_iter()
            .map(|(key, value)| (key, coerce(&value)))
            .collect();
        let skills = entries(&path, Some("skills"))
            .into_iter()
            .map(|(key, value)| {
                let slugs = crate::js::strings(Some(&value));
                (key, slugs)
            })
            .collect();
        let pending = entries(&pending_path(home), None)
            .into_iter()
            .map(|(key, value)| (key, coerce(&value)))
            .collect();
        Self {
            home: home.to_path_buf(),
            files,
            skills,
            pending,
        }
    }

    /// Writes the manifest and forgets the writes in course that it now records.
    pub fn save(&mut self) -> io::Result<()> {
        let files = self
            .files
            .iter()
            .map(|(key, digest)| (key.as_str().into(), text(digest)))
            .collect();
        let skills = self
            .skills
            .iter()
            .map(|(root, slugs)| {
                let mut slugs: Vec<JsString> = slugs.iter().map(|s| s.as_str().into()).collect();
                slugs.sort();
                let slugs = slugs.into_iter().map(JsValue::String).collect();
                (root.as_str().into(), JsValue::Array(slugs))
            })
            .collect();
        let payload = object([
            ("version", number(MANIFEST_VERSION)),
            ("files", sorted(files)),
            ("skills", sorted(skills)),
        ]);
        write(&manifest_path(&self.home), &payload)?;
        let before = self.pending.len();
        let files = &self.files;
        self.pending
            .retain(|key, digest| files.get(key) != Some(digest));
        if self.pending.len() != before {
            self.write_pending()?;
        }
        Ok(())
    }

    fn write_pending(&self) -> io::Result<()> {
        let path = pending_path(&self.home);
        if self.pending.is_empty() {
            return files::remove_path(&path);
        }
        let entries = self
            .pending
            .iter()
            .map(|(key, digest)| (key.as_str().into(), text(digest)))
            .collect();
        write(&path, &JsValue::Object(entries))
    }

    /// Records, before writing, the digest a region is about to have.
    pub(crate) fn intend(&mut self, path: &Path, region: &Region, digest: &str) -> io::Result<()> {
        self.pending
            .insert(region.manifest_key(path), digest.to_owned());
        self.write_pending()
    }

    /// Puts back what [`Self::intend`] replaced, for a write that did not happen.
    pub(crate) fn withdraw(&mut self, path: &Path, region: &Region, previous: Option<String>) {
        let key = region.manifest_key(path);
        match previous {
            Some(digest) => self.pending.insert(key, digest),
            None => self.pending.remove(&key),
        };
        // An entry that cannot be rewritten only matches content the hub meant to write.
        let _ = self.write_pending();
    }

    pub(crate) fn intended(&self, path: &Path, region: &Region) -> Option<String> {
        self.pending.get(&region.manifest_key(path)).cloned()
    }

    /// Whether a path is recorded or was about to be written.
    pub(crate) fn knows(&self, path: &Path, region: &Region) -> bool {
        self.digest_for(path, region).is_some() || self.intended(path, region).is_some()
    }

    /// Every managed key, recorded or in course.
    pub(crate) fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .files
            .keys()
            .chain(self.pending.keys())
            .cloned()
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    pub(crate) fn forget(&mut self, key: &str) -> io::Result<()> {
        self.files.remove(key);
        if self.pending.remove(key).is_some() {
            self.write_pending()?;
        }
        Ok(())
    }

    /// The slugs under a root, with those of a run cut before the manifest was saved. A file or
    /// link of such a run counts only while it holds what was about to be written.
    pub(crate) fn claimed_skills(&self, root: &Path) -> Vec<String> {
        let mut slugs = self.skills_for(root);
        let prefix = format!("{}{MAIN_SEPARATOR}", root.display());
        for (key, digest) in &self.pending {
            let Some((path, _)) = key.rsplit_once('#') else {
                continue;
            };
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let slug = rest.split(MAIN_SEPARATOR).next().unwrap_or_default();
            let entry = root.join(slug);
            let claimed = std::fs::symlink_metadata(&entry).is_ok_and(|info| info.is_dir())
                || region_digest(&entry, &Region::tree())
                    .is_ok_and(|found| found.as_ref() == Some(digest));
            if claimed && !slugs.iter().any(|known| known == slug) {
                slugs.push(slug.to_owned());
            }
        }
        slugs.sort();
        slugs
    }

    pub fn digest_for(&self, path: &Path, region: &Region) -> Option<&str> {
        self.files
            .get(&region.manifest_key(path))
            .map(String::as_str)
    }

    /// The digest the hub expects of a region that holds `current`: that of a write in course
    /// when it is the one found.
    pub(crate) fn expected(
        &self,
        path: &Path,
        region: &Region,
        current: Option<&str>,
    ) -> Option<String> {
        let pending = self.pending.get(&region.manifest_key(path));
        if current.is_some() && pending.map(String::as_str) == current {
            return current.map(str::to_owned);
        }
        self.digest_for(path, region).map(str::to_owned)
    }

    pub(crate) fn record(&mut self, path: &Path, region: &Region, digest: Option<String>) {
        let key = region.manifest_key(path);
        match digest {
            Some(digest) => {
                self.files.insert(key, digest);
            }
            None => {
                self.files.remove(&key);
            }
        }
    }

    /// Forgets the regions of `path` and of everything below it.
    pub(crate) fn forget_under(&mut self, path: &Path) {
        let own = format!("{}#", path.display());
        let nested = format!("{}{MAIN_SEPARATOR}", path.display());
        let kept =
            |key: &String, _: &mut String| !key.starts_with(&own) && !key.starts_with(&nested);
        self.files.retain(kept);
        let before = self.pending.len();
        self.pending.retain(kept);
        if self.pending.len() != before {
            // A stale entry of a removed file matches nothing.
            let _ = self.write_pending();
        }
    }

    pub fn skills_for(&self, root: &Path) -> Vec<String> {
        let mut slugs = self
            .skills
            .get(root.to_string_lossy().as_ref())
            .cloned()
            .unwrap_or_default();
        slugs.sort();
        slugs
    }

    pub(crate) fn add_skill(&mut self, root: &Path, slug: &str) {
        let bucket = self
            .skills
            .entry(root.to_string_lossy().into_owned())
            .or_default();
        if !bucket.iter().any(|existing| existing == slug) {
            bucket.push(slug.to_owned());
        }
    }

    pub(crate) fn drop_skill(&mut self, root: &Path, slug: &str) {
        let root = root.to_string_lossy();
        if let Some(bucket) = self.skills.get_mut(root.as_ref()) {
            bucket.retain(|existing| existing != slug);
            if bucket.is_empty() {
                self.skills.remove(root.as_ref());
            }
        }
    }
}
