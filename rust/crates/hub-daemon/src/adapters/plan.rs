//! Changes planned against what is on disk. A change carries the edit, not the resulting file, so
//! that it can be computed again over the content found right before writing.

use std::path::{Path, PathBuf};

use hub_js::{JsString, JsValue};

use super::clients::same_path;
use super::document::Document;
use super::manifest::Manifest;
use super::region::{
    Region, RegionKind, Unreadable, config_text, content_digest, digest, is_hub_command,
    is_hub_hook, parse_failure, read_region,
};
use super::toml;
use crate::js::{object, text};

#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    /// The whole content of a file that is of the hub.
    Content(String),
    /// Assigns one key of a JSON document, or removes it.
    JsonValue(Option<Document>),
    /// Replaces the items of a list that start with the prefix of the region.
    JsonList(Vec<String>),
    /// Replaces the hook groups of the hub, event by event.
    JsonHooks(Vec<(JsString, Vec<Document>)>),
    /// Leaves an object as one table of a TOML file.
    Toml(JsValue),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Write(Edit),
    Symlink(PathBuf),
    Delete,
    /// An equivalent region is recorded without being rewritten.
    Adopt,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FileChange {
    pub home: PathBuf,
    pub path: PathBuf,
    pub action: Action,
    pub region: Region,
    pub expected_digest: Option<String>,
    /// Permissions of a file that does not exist yet; an existing one keeps its own.
    pub mode: u32,
    pub summary: String,
    pub cli_kind: String,
    pub skills_root: Option<PathBuf>,
    pub skill_slug: Option<String>,
}

/// A managed region that on disk does not say what the hub left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriftItem {
    pub path: String,
    pub region: String,
    pub reason: String,
    pub expected_digest: Option<String>,
    pub found_digest: Option<String>,
}

impl DriftItem {
    pub fn new(path: &Path, region: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            path: path.to_string_lossy().into_owned(),
            region: region.into(),
            reason: reason.into(),
            expected_digest: None,
            found_digest: None,
        }
    }

    pub(crate) fn digests(mut self, expected: Option<&str>, found: Option<&str>) -> Self {
        self.expected_digest = expected.map(str::to_owned);
        self.found_digest = found.map(str::to_owned);
        self
    }

    pub fn describe(&self) -> String {
        format!("{} [{}]: {}", self.path, self.region, self.reason)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub changes: Vec<FileChange>,
    pub drift: Vec<DriftItem>,
}

impl Plan {
    pub fn extend(&mut self, other: Plan) {
        self.changes.extend(other.changes);
        self.drift.extend(other.drift);
    }
}

/// What every planner of one client shares.
pub struct Planner<'a> {
    pub home: &'a Path,
    pub manifest: &'a Manifest,
    pub cli_kind: &'a str,
}

fn wrong_type(key: &str, kind: &str) -> Unreadable {
    Unreadable(format!("'{key}' no es {kind}; el hub no lo reemplaza"))
}

/// A group without the commands of the hub; `None` when nothing else was in it.
pub(super) fn of_the_person(group: &Document) -> Option<Document> {
    if !is_hub_hook(&value_of(group)) {
        return Some(group.clone());
    }
    let mut kept = group.clone();
    let Some(Document::Array(hooks)) = kept.get_mut("hooks") else {
        return None;
    };
    hooks.retain(|hook| !is_hub_command(&value_of(hook)));
    (!hooks.is_empty()).then_some(kept)
}

/// The object that holds the last key of a path, creating the ones missing on the way. A key of
/// another type is left as it is.
fn parent<'a>(
    mut document: &'a mut Document,
    keys: &[String],
) -> Result<&'a mut Document, Unreadable> {
    for key in keys {
        if document.get(key).is_none() {
            document.set(key, Document::empty());
        }
        document = match document.get_mut(key) {
            Some(found @ Document::Object(_)) => found,
            _ => return Err(wrong_type(key, "un objeto")),
        };
    }
    Ok(document)
}

fn value_of(document: &Document) -> JsValue {
    hub_js::parse(&document.to_text()).unwrap_or(JsValue::Null)
}

fn root_object(path: &Path, content: Option<&str>) -> Result<Document, Unreadable> {
    let content = content.unwrap_or_default();
    if content.trim().is_empty() {
        return Ok(Document::empty());
    }
    match Document::parse(content) {
        Ok(document @ Document::Object(_)) => Ok(document),
        Ok(_) => Err(Unreadable(format!(
            "{} no tiene un objeto JSON en la raíz",
            path.display()
        ))),
        Err(error) => Err(parse_failure(path, content, &error)),
    }
}

impl Edit {
    /// The content of the file once the edit is applied over `current`.
    pub fn render(
        &self,
        path: &Path,
        region: &Region,
        current: Option<&str>,
    ) -> Result<String, Unreadable> {
        if let Self::Content(content) = self {
            return Ok(content.clone());
        }
        if let Self::Toml(value) = self {
            let mut document = toml::parse(path, current.unwrap_or_default())?;
            toml::set(&mut document, &region.key_path, value)?;
            return Ok(document.to_string());
        }
        let mut document = root_object(path, current)?;
        let written = |document: &Document| match current {
            Some(original) => document.to_text_over(original),
            None => document.to_text(),
        };
        let Some((last, keys)) = region.key_path.split_last() else {
            return Ok(written(&document));
        };
        match self {
            Self::Content(_) | Self::Toml(_) => {}
            Self::JsonValue(Some(value)) => {
                parent(&mut document, keys)?.set(last, value.clone());
            }
            Self::JsonValue(None) => {
                let mut found = Some(&mut document);
                for key in keys {
                    found = found.and_then(|object| object.get_mut(key));
                }
                if let Some(object) = found {
                    object.remove(last);
                }
            }
            Self::JsonList(values) => {
                let holder = parent(&mut document, keys)?;
                let kept = match holder.get(last) {
                    None => Vec::new(),
                    Some(Document::Array(items)) => items
                        .iter()
                        .filter(|item| {
                            !item.as_string().is_some_and(|text| {
                                text.to_string_lossy().starts_with(&region.prefix)
                            })
                        })
                        .cloned()
                        .collect(),
                    Some(_) => return Err(wrong_type(&region.key_path.join("."), "una lista")),
                };
                let added = values
                    .iter()
                    .map(|value| Document::from_value(&text(value)));
                holder.set(
                    last,
                    Document::Array(kept.into_iter().chain(added).collect()),
                );
            }
            Self::JsonHooks(desired) => {
                let hooks = parent(&mut document, &region.key_path)?;
                let mut events: Vec<JsString> = Vec::new();
                if let Some(entries) = hooks.as_object_mut() {
                    events.extend(entries.iter().map(|(event, _)| event.clone()));
                }
                events.extend(desired.iter().map(|(event, _)| event.clone()));
                let mut seen = std::collections::HashSet::new();
                for event in events
                    .into_iter()
                    .filter(|event| seen.insert(event.clone()))
                {
                    let name = event.to_string_lossy();
                    let mut groups = match hooks.get(&name) {
                        None => Vec::new(),
                        Some(Document::Array(groups)) => {
                            groups.iter().filter_map(of_the_person).collect()
                        }
                        Some(_) => {
                            return Err(Unreadable("La lista de hooks no es válida".into()));
                        }
                    };
                    if let Some((_, own)) = desired.iter().find(|(found, _)| *found == event) {
                        groups.extend(own.iter().cloned());
                    }
                    hooks.set(&name, Document::Array(groups));
                }
            }
        }
        Ok(written(&document))
    }
}

/// Content under the managed key that the hub did not write.
fn foreign(
    path: &Path,
    region: &Region,
    current: Option<&str>,
    desired: Option<&str>,
    expected: Option<&str>,
) -> Option<DriftItem> {
    if current.is_none() || current == desired || current == expected {
        return None;
    }
    Some(
        DriftItem::new(
            path,
            region.label(),
            "hay contenido que el hub no escribió bajo la clave que gestiona; no se pisa",
        )
        .digests(expected, current),
    )
}

impl Planner<'_> {
    fn change(&self, path: &Path, region: Region, action: Action) -> FileChange {
        FileChange {
            home: self.home.to_path_buf(),
            path: path.to_path_buf(),
            action,
            region,
            expected_digest: None,
            mode: 0o600,
            summary: String::new(),
            cli_kind: self.cli_kind.to_owned(),
            skills_root: None,
            skill_slug: None,
        }
    }

    fn blocked(&self, path: &Path, region: &Region, error: Unreadable) -> Plan {
        Plan {
            changes: Vec::new(),
            drift: vec![DriftItem::new(path, region.label(), error.0)],
        }
    }

    /// Plans an edit of a configuration file whose region should end with the digest `desired`. `trusted`
    /// lists values that count as of the hub when nothing is recorded yet, and `adopt` records an
    /// already correct value.
    fn edit(
        &self,
        path: &Path,
        region: Region,
        edit: Edit,
        summary: &str,
        trusted: &[JsValue],
        adopt: bool,
    ) -> Plan {
        let read = read_region(path, &region)
            .and_then(|current| Ok((digest(current.as_ref()), config_text(path)?)));
        let (current, content) = match read {
            Ok(found) => found,
            Err(error) => return self.blocked(path, &region, error),
        };
        let rendered = edit.render(path, &region, content.as_deref());
        let rendered = rendered.and_then(|next| content_digest(path, &next, &region));
        let desired = match rendered {
            Ok(desired) => desired,
            Err(error) => return self.blocked(path, &region, error),
        };
        let recorded = self.manifest.digest_for(path, &region);
        // What a program leaves while it rewrites the file: writing over it would drop the rest.
        if recorded.is_some() && content.as_ref().is_some_and(|it| it.trim().is_empty()) {
            let reason = format!(
                "{} está vacío y el hub había escrito en él; no lo toca. Si lo vaciaste a \
                 propósito, borralo: el hub lo crea de nuevo",
                path.display()
            );
            return self.blocked(path, &region, Unreadable(reason));
        }
        let expected = self.manifest.expected(path, &region, current.as_deref());
        let trusted = recorded.is_none()
            && current.is_some()
            && trusted.iter().any(|value| digest(Some(value)) == current);
        let known = if trusted {
            current.as_deref()
        } else {
            expected.as_deref()
        };
        if let Some(item) = foreign(path, &region, current.as_deref(), desired.as_deref(), known) {
            return Plan {
                changes: Vec::new(),
                drift: vec![item],
            };
        }
        let action = if current != desired {
            Action::Write(edit)
        } else {
            // A write cut before the manifest was saved is recorded now.
            let unrecorded = recorded != desired.as_deref();
            let interrupted = recorded != expected.as_deref();
            if desired.is_none() || !(unrecorded && (adopt || interrupted)) {
                return Plan::default();
            }
            Action::Adopt
        };
        let mut change = self.change(path, region, action);
        change.expected_digest = current;
        change.summary = match (&change.action, summary) {
            (Action::Adopt, summary) => format!("{summary} (configuración existente registrada)"),
            (_, "") => format!("{}: {}", path.display(), change.region.label()),
            (_, summary) => summary.to_owned(),
        };
        Plan {
            changes: vec![change],
            drift: Vec::new(),
        }
    }

    /// Leaves `value` under `keys` without touching any other key of the file.
    pub fn json_value(
        &self,
        path: &Path,
        keys: &[&str],
        value: Option<&JsValue>,
        summary: &str,
    ) -> Plan {
        self.trusted_json_value(path, keys, value, summary, &[], false)
    }

    pub(crate) fn trusted_json_value(
        &self,
        path: &Path,
        keys: &[&str],
        value: Option<&JsValue>,
        summary: &str,
        trusted: &[JsValue],
        adopt: bool,
    ) -> Plan {
        let region = Region::new(RegionKind::JsonValue, keys, "");
        let edit = Edit::JsonValue(value.map(Document::from_value));
        self.edit(path, region, edit, summary, trusted, adopt)
    }

    /// Leaves `value` as the table of `keys` without touching the rest of a TOML file.
    pub fn toml_table(&self, path: &Path, keys: &[&str], value: &JsValue, summary: &str) -> Plan {
        let region = Region::new(RegionKind::TomlTable, keys, "");
        let edit = Edit::Toml(value.clone());
        self.edit(path, region, edit, summary, &[], false)
    }

    /// Synchronizes only the items of a list that start with `prefix`.
    pub fn json_list(
        &self,
        path: &Path,
        keys: &[&str],
        prefix: &str,
        values: &[String],
        summary: &str,
    ) -> Plan {
        let region = Region::new(RegionKind::JsonPrefixedList, keys, prefix);
        let mut units: Vec<JsString> = values.iter().map(|v| v.as_str().into()).collect();
        units.sort();
        units.dedup();
        let values = units.iter().map(JsString::to_string_lossy).collect();
        self.edit(path, region, Edit::JsonList(values), summary, &[], false)
    }

    /// Owns only the hook groups of the hub. `events` is an object of lists of groups.
    pub fn json_hooks(&self, path: &Path, keys: &[&str], events: &JsValue) -> Plan {
        let region = Region::new(RegionKind::JsonHooks, keys, "");
        let JsValue::Object(events) = events else {
            return Plan::default();
        };
        let desired = events
            .iter()
            .filter_map(|(event, groups)| match groups {
                JsValue::Array(groups) => Some((
                    event.clone(),
                    groups.iter().map(Document::from_value).collect(),
                )),
                _ => None,
            })
            .collect();
        let edit = Edit::JsonHooks(desired);
        let summary = "Eventos de sesión para notas de memoria";
        self.edit(path, region, edit, summary, &[], false)
    }

    pub fn file_write(&self, path: &Path, content: String, mode: u32, summary: &str) -> Plan {
        let region = Region::tree();
        let found = read_region(path, &region).and_then(|current| {
            let desired = content_digest(path, &content, &region)?;
            Ok((digest(current.as_ref()), desired))
        });
        let (current, desired) = match found {
            Ok(found) => found,
            Err(error) => return self.blocked(path, &region, error),
        };
        let expected = self.manifest.expected(path, &region, current.as_deref());
        let item = foreign(
            path,
            &region,
            current.as_deref(),
            desired.as_deref(),
            expected.as_deref(),
        );
        if let Some(item) = item {
            return Plan {
                changes: Vec::new(),
                drift: vec![item],
            };
        }
        let unrecorded = self.manifest.digest_for(path, &region) != expected.as_deref();
        let action = if current != desired {
            Action::Write(Edit::Content(content))
        } else if unrecorded {
            Action::Adopt
        } else {
            return Plan::default();
        };
        let mut change = self.change(path, region, action);
        change.expected_digest = current;
        change.mode = mode;
        change.summary = match summary {
            "" => path.display().to_string(),
            summary => summary.to_owned(),
        };
        Plan {
            changes: vec![change],
            drift: Vec::new(),
        }
    }

    /// Links `path` to `target`. An identical link already there is of the person. `copy` is the digest of a copy made
    /// where links are not allowed, when `target` does not exist yet.
    pub fn symlink(
        &self,
        path: &Path,
        target: &Path,
        copy: Option<JsValue>,
        summary: &str,
    ) -> Plan {
        let region = Region::tree();
        let current = match read_region(path, &region) {
            Ok(current) => current,
            Err(error) => return self.blocked(path, &region, error),
        };
        let desired = digest(Some(&object([(
            "symlink",
            text(&target.to_string_lossy()),
        )])));
        let current_digest = digest(current.as_ref());
        // A relative link, as `npx skills` leaves them, and the absolute one are the same target.
        let same_target = current
            .as_ref()
            .and_then(|found| found.get("symlink"))
            .and_then(JsValue::as_str_units)
            .is_some_and(|link| {
                let base = path.parent().unwrap_or(Path::new("."));
                same_path(&base.join(link.to_string_lossy()), target)
            });
        let summary = match summary {
            "" => format!("{} -> {}", path.display(), target.display()),
            summary => summary.to_owned(),
        };
        if current_digest == desired || same_target {
            // Only the record of a write in course proves that the hub made the link.
            let recorded = self.manifest.digest_for(path, &region).is_some();
            let interrupted = current_digest.is_some()
                && self
                    .manifest
                    .expected(path, &region, current_digest.as_deref())
                    == current_digest;
            if recorded || !interrupted {
                return Plan::default();
            }
            let mut change = self.change(path, region, Action::Adopt);
            change.expected_digest = current_digest;
            change.summary = format!("{summary} (enlace de una escritura interrumpida registrado)");
            return Plan {
                changes: vec![change],
                drift: Vec::new(),
            };
        }
        // An up to date copy, left where the link could not be created, is as good.
        let target_tree = match copy {
            Some(copy) => Ok(Some(copy)),
            None => read_region(target, &region),
        };
        match target_tree {
            Ok(tree) if current.is_some() && current_digest == digest(tree.as_ref()) => {
                return Plan::default();
            }
            Ok(_) => {}
            Err(error) => return self.blocked(path, &region, error),
        }
        let expected = self
            .manifest
            .expected(path, &region, current_digest.as_deref());
        let item = foreign(
            path,
            &region,
            current_digest.as_deref(),
            desired.as_deref(),
            expected.as_deref(),
        );
        if let Some(item) = item {
            return Plan {
                changes: Vec::new(),
                drift: vec![item],
            };
        }
        let mut change = self.change(path, region, Action::Symlink(target.to_path_buf()));
        change.expected_digest = current_digest;
        change.summary = summary;
        Plan {
            changes: vec![change],
            drift: Vec::new(),
        }
    }

    /// Removes something the hub created. What the person modified is reported and left.
    pub fn delete(&self, path: &Path, summary: &str) -> Plan {
        let region = Region::tree();
        let current = match read_region(path, &region) {
            Ok(current) => digest(current.as_ref()),
            Err(error) => return self.blocked(path, &region, error),
        };
        let expected = self.manifest.expected(path, &region, current.as_deref());
        if current.is_some() && expected.is_some() && current != expected {
            let item = DriftItem::new(
                path,
                region.label(),
                "se iba a borrar porque salió del snapshot, pero está modificado; se deja como está",
            )
            .digests(expected.as_deref(), current.as_deref());
            return Plan {
                changes: Vec::new(),
                drift: vec![item],
            };
        }
        let mut change = self.change(path, region, Action::Delete);
        change.expected_digest = current;
        change.summary = match summary {
            "" => format!("borrar {}", path.display()),
            summary => summary.to_owned(),
        };
        Plan {
            changes: vec![change],
            drift: Vec::new(),
        }
    }
}
