//! What a client that does not reload by itself has not loaded yet.

use std::collections::{HashMap, HashSet};

use hub_contracts::core::SkillSource;
use hub_js::{JsValue, locale_compare};
use hub_memory::data::{js, object, string};
use hub_memory::error::Result;

use crate::matrix::hot_reload;
use crate::policy::Snapshot;
use crate::store::{Agent, Machine, Sql};

fn items<'a>(snapshot: &'a JsValue, name: &str) -> Vec<(String, &'a JsValue)> {
    let Some(JsValue::Array(items)) = snapshot.get(name) else {
        return Vec::new();
    };
    let slug = |item: &'a JsValue| Some((string(item.get("slug"))?, item));
    items.iter().filter_map(slug).collect()
}

fn sorted(mut slugs: Vec<&String>) -> (usize, JsValue) {
    slugs.sort_by(|a, b| locale_compare(a, b));
    let shown = slugs.iter().map(|slug| js(slug.as_str())).collect();
    (slugs.len(), JsValue::Array(shown))
}

/// `None` when nothing the person would notice is different.
fn changes(before: &JsValue, after: &JsValue) -> Option<JsValue> {
    let (skills_before, skills_after) = (items(before, "skills"), items(after, "skills"));
    let old: HashMap<&String, &JsValue> = skills_before
        .iter()
        .map(|(slug, item)| (slug, *item))
        .collect();
    let (mut added, mut changed, mut auto) = (Vec::new(), Vec::new(), Vec::new());
    for (slug, skill) in &skills_after {
        let different = |name: &str, old: &JsValue| old.get(name) != skill.get(name);
        match old.get(slug) {
            None => added.push(slug),
            Some(old) if different("content_hash", old) || different("description", old) => {
                changed.push(slug);
            }
            Some(_) => continue,
        }
        let external = SkillSource::External.as_str();
        if string(skill.get("source")).as_deref() == Some(external) {
            auto.push(slug);
        }
    }
    let missing = |from: &'_ [(String, &JsValue)], other: &[(String, &JsValue)]| {
        let other: HashSet<&String> = other.iter().map(|(slug, _)| slug).collect();
        let absent = from
            .iter()
            .map(|(slug, _)| slug)
            .filter(|slug| !other.contains(slug));
        sorted(absent.collect())
    };
    let (servers_before, servers_after) = (items(before, "servers"), items(after, "servers"));
    let removed = missing(&skills_before, &skills_after);
    let new_servers = missing(&servers_after, &servers_before);
    let gone_servers = missing(&servers_before, &servers_after);
    let (added, changed) = (sorted(added), sorted(changed));
    let count = added.0 + changed.0 + removed.0 + new_servers.0 + gone_servers.0;
    (count > 0).then(|| {
        object([
            (
                "skills",
                object([
                    ("added", added.1),
                    ("removed", removed.1),
                    ("changed", changed.1),
                    ("auto", sorted(auto).1),
                ]),
            ),
            (
                "servers",
                object([("added", new_servers.1), ("removed", gone_servers.1)]),
            ),
        ])
    })
}

pub struct Pending {
    /// `None` when the snapshot the client listed is not kept any more, or the difference is not
    /// one the person would notice.
    pub changes: Option<JsValue>,
    listed: String,
}

impl Pending {
    /// `None` when the client reloads by itself, never listed or has what is current.
    pub fn of(sql: &Sql<'_>, agent: &Agent, current: &Snapshot) -> Result<Option<Self>> {
        let listed = agent.last_listed_hash.clone().filter(|hash| {
            !hash.is_empty() && *hash != current.hash && !hot_reload(&agent.cli_kind)
        });
        let Some(listed) = listed else {
            return Ok(None);
        };
        let previous = sql.stored_snapshot(&agent.id, &listed)?;
        let changes = previous.and_then(|previous| changes(&previous, &current.body));
        Ok(Some(Self { changes, listed }))
    }

    pub fn view(self, agent: &Agent, machine: &Machine, current: &Snapshot) -> JsValue {
        object([
            ("agent_id", js(agent.id.as_str())),
            ("cli_kind", js(agent.cli_kind.as_str())),
            ("machine_hostname", js(machine.hostname.as_str())),
            ("snapshot_hash", js(current.hash.as_str())),
            ("listed_hash", js(self.listed)),
            ("changes", self.changes.unwrap_or(JsValue::Null)),
        ])
    }
}
