//! What the local daemon asks for and reports.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hub_contracts::core::{SkillSource, now_iso};
use hub_contracts::modules::module_states;
use hub_js::JsValue;
use hub_memory::data::{Data, js, object};
use hub_memory::error::Result;
use hub_memory::{Request, Response, Switches};
use regress::Regex;
use serde_json::json;
use tokio::time::Instant;

use super::{Answer, Endpoint, done, empty, ok, quick, slow};
use crate::events::Scope;
use crate::hub::Hub;
use crate::input::{
    body, catalog_slug, flag, integer, maybe, optional, query, refuse, required, restorable,
};
use crate::ledger::{self, Actor, Entry};
use crate::policy::Snapshot;
use crate::session::{self, Daemon};
use crate::store::{Agent, External, Fields, NewSkill, NewToolCall, Skill, Sql};
use crate::{unmanaged, views};

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/api/sync/bootstrap", bootstrap),
    slow("GET", "/api/sync/snapshot/:agentId", snapshot),
    quick("POST", "/api/sync/report", report),
    quick("POST", "/api/sync/tool-call", tool_call),
    quick("PUT", "/api/sync/external-skills", external_skills),
];

fn bootstrap(hub: &Hub, request: &Request) -> Result<Response> {
    hub.store.work(|sql| {
        let daemon = session::daemon(sql, request)?;
        let states = module_states(|module| hub.store.enabled(module));
        ok(object([
            ("modules", js(json!(states))),
            ("machine_id", js(daemon.machine.id.as_str())),
            ("user_email", js(daemon.user.email.as_str())),
            ("agents", views::agents(sql, &daemon.machine)?),
        ]))
    })
}

fn agent_of(sql: &Sql<'_>, daemon: &Daemon, id: &str) -> Result<Agent> {
    let agent = sql.agent(id)?;
    match agent.filter(|agent| agent.machine_id == daemon.machine.id) {
        Some(agent) => Ok(agent),
        None => refuse(404, "agente inexistente en esta maquina"),
    }
}

/// Answers at once, or when the policy is not the one the daemon knows, or 304 at the end.
fn snapshot(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let known = query(&request, "known_hash");
        let seconds = query(&request, "wait").and_then(|text| integer(&text));
        let seconds = u64::try_from(seconds.unwrap_or(0)).unwrap_or(0);
        let deadline = Instant::now() + Duration::from_secs(seconds).min(hub.config.long_poll);
        let id = request.param("agentId").unwrap_or_default().to_owned();
        let user = hub.store.work(|sql| {
            let daemon = session::daemon(sql, &request)?;
            agent_of(sql, &daemon, &id)?;
            Ok(daemon.user.id)
        })?;
        // From before the first look: a change between the look and the wait is not missed.
        let keys = vec![Scope::Agent.key(&id), Scope::User.key(&user)];
        let mut changes = hub.store.bus().subscribe(keys);
        loop {
            let found = hub.store.work(|sql| {
                let Some(agent) = sql.agent(&id)? else {
                    return refuse(404, "agente inexistente en esta maquina");
                };
                let machine = agent.machine_id.clone();
                let snapshot = Snapshot::of(sql, agent)?;
                if known.as_ref() == Some(&snapshot.hash) {
                    return Ok(None);
                }
                let payload = snapshot.payload();
                sql.store_snapshot(&id, &snapshot.hash, &payload)?;
                let hash = vec![("last_snapshot_hash", snapshot.hash.into())];
                sql.update_machine(&machine, hash)?;
                Ok(Some(payload))
            })?;
            if let Some(payload) = found {
                return ok(payload);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let changed = request.cancel.or(changes.changed(left)).await;
            if left.is_zero() || changed != Some(true) {
                return Ok(empty(304));
            }
        }
    })
}

/// What a parser says can carry a line of the file of the client, with its credentials.
fn without_parser_text(detail: &str) -> String {
    // The next lines of its message do not start with an absolute path, as those of the report do.
    static MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        let pattern = r"(no es (?:TOML|JSON) válido):[^\n]*(?:\n(?!\/|[A-Za-z]:\\)[^\n]*)*";
        Regex::new(pattern).ok()
    });
    let clean = |re: &Regex| re.replace_all(detail, "$1 (parse_error)");
    MESSAGE.as_ref().map(clean).unwrap_or_default()
}

/// The skills of the account of a Claude Desktop, as the daemon read them.
fn account_skills(report: &Data) -> JsValue {
    let skills = match report.get("skills") {
        Some(JsValue::Array(skills)) => skills.as_slice(),
        _ => &[],
    };
    let skills = skills.iter().filter_map(|item| {
        let item = Data::new(Some(item));
        let slug = item.string("slug").filter(|slug| !slug.is_empty())?;
        let stale = item.string("status").as_deref() == Some("stale");
        let status = if stale { "stale" } else { "synced" };
        Some(object([("slug", js(slug)), ("status", js(status))]))
    });
    let at = report.string("checked_at").filter(|at| !at.is_empty());
    object([
        ("checked_at", js(at.unwrap_or_else(now_iso))),
        ("skills", views::list(skills)),
    ])
}

fn report(hub: &Hub, request: &Request) -> Result<Response> {
    hub.store.work(|sql| {
        let daemon = session::daemon(sql, request)?;
        let data = body(request)?;
        let agent = agent_of(sql, &daemon, &required(&data, "agent_id")?)?;
        let mut fields = Fields::new();
        if let Some(hash) = data.string("listed_hash") {
            fields.push(("last_listed_hash", hash.into()));
        }
        if flag(&data, "connected") == Some(true) {
            fields.push(("last_connected_at", now_iso().into()));
        }
        if let Some(drift) = flag(&data, "drift_detected") {
            fields.push(("drift_detected", drift.into()));
        }
        if let Some(detail) = data.string("drift_detail") {
            fields.push(("drift_detail", without_parser_text(&detail).into()));
        }
        if let Some(skills @ JsValue::Object(_)) = data.get("account_skills") {
            let skills = account_skills(&Data::new(Some(skills)));
            fields.push(crate::store::column("account_skills", &skills));
        }
        if let Some(report) = data.get("unmanaged") {
            fields.push(crate::store::column("unmanaged", &unmanaged::read(report)?));
        }
        sql.update_agent(&agent.id, fields)?;
        if let Some(hash) = data.string("synced_hash") {
            sql.save_client_sync(&agent.id, &hash)?;
        }
        done()
    })
}

fn tool_call(hub: &Hub, request: &Request) -> Result<Response> {
    hub.store.work(|sql| {
        let daemon = session::daemon(sql, request)?;
        let data = body(request)?;
        let agent = agent_of(sql, &daemon, &required(&data, "agent_id")?)?;
        let duration = match data.get("duration_ms") {
            Some(JsValue::Number(duration)) => *duration,
            _ => 0.0,
        };
        sql.insert_tool_call(NewToolCall {
            organization_id: daemon.user.organization_id,
            agent_instance_id: Some(agent.id),
            user_id: Some(daemon.user.id),
            server_slug: optional(&data, "server_slug")?,
            tool_name: optional(&data, "tool_name")?,
            exposed_name: optional(&data, "exposed_name")?,
            decision: maybe(&data, "decision")?.unwrap_or_else(|| "allow".to_owned()),
            denial_reason: optional(&data, "denial_reason")?,
            args_digest: optional(&data, "args_digest")?,
            duration_ms: duration,
            error: optional(&data, "error")?,
            ..NewToolCall::default()
        })?;
        done()
    })
}

/// A skill of the library of the computer.
struct Found {
    slug: String,
    display_name: String,
    description: String,
    body: String,
    tree_hash: String,
    path: String,
    reference: String,
}

impl Found {
    fn read(slug: &str, item: &Data) -> Result<Self> {
        let or = |value: String, other: &str| {
            if value.is_empty() {
                other.into()
            } else {
                value
            }
        };
        Ok(Self {
            slug: slug.to_owned(),
            display_name: or(optional(item, "display_name")?, slug),
            description: optional(item, "description")?,
            body: optional(item, "body")?,
            tree_hash: optional(item, "tree_hash")?,
            path: optional(item, "source_path")?,
            reference: optional(item, "source_ref")?,
        })
    }

    fn insert(&self, sql: &Sql<'_>, daemon: &Daemon) -> Result<()> {
        let id = sql.insert_skill(NewSkill {
            user_id: &daemon.user.id,
            slug: &self.slug,
            display_name: &self.display_name,
            description: &self.description,
            body: &self.body,
            content_hash: &self.tree_hash,
            external: Some(External {
                path: &self.path,
                reference: &self.reference,
                machine_id: &daemon.machine.id,
            }),
        })?;
        let detail = object([
            ("slug", js(self.slug.as_str())),
            ("source_path", js(self.path.as_str())),
            ("source_ref", js(self.reference.as_str())),
        ]);
        note(sql, daemon, "skill.imported", &id, detail)
    }

    /// `false` when the hub already has it like this.
    fn update(&self, sql: &Sql<'_>, skill: &Skill) -> Result<bool> {
        let moved = skill.content_hash != self.tree_hash;
        let same = skill.display_name == self.display_name
            && skill.description == self.description
            && skill.body == self.body
            && skill.source_path == self.path
            && skill.source_ref == self.reference;
        if same && !moved {
            return Ok(false);
        }
        let mut fields: Fields = vec![
            ("display_name", self.display_name.clone().into()),
            ("description", self.description.clone().into()),
            ("body", self.body.clone().into()),
            ("source_path", self.path.clone().into()),
            ("source_ref", self.reference.clone().into()),
        ];
        if moved {
            fields.push(("content_hash", self.tree_hash.clone().into()));
            fields.push(("version", (skill.version + 1).into()));
        }
        sql.update_skill(&skill.id, fields)?;
        Ok(true)
    }
}

fn note(sql: &Sql<'_>, daemon: &Daemon, action: &str, id: &str, detail: JsValue) -> Result<()> {
    let entry = Entry {
        organization_id: &daemon.user.organization_id,
        actor: Actor::Named(&format!("daemon@{}", daemon.machine.hostname)),
        action,
        target: ("skill", id),
        detail,
    };
    ledger::record(sql, entry)
}

/// Why a skill of the library cannot take a name that is not its own yet.
fn taken(sql: &Sql<'_>, user: &str, slug: &str) -> Result<Option<&'static str>> {
    if let Some(other) = sql.skill_by_slug(user, slug)? {
        return Ok(Some(match other.source {
            SkillSource::Hub => "ya existe una skill del hub con ese slug",
            SkillSource::External => "ya la reporta otra máquina",
        }));
    }
    let deleted = sql.deleted_skill_by_slug(user, slug)?;
    let deleted = deleted.and_then(|skill| skill.deleted_at);
    let held = deleted.is_some_and(|at| restorable(&at));
    Ok(held.then_some("hay una skill del hub borrada que todavía se puede restaurar"))
}

/// The whole library of a computer: what it does not name any more goes, with its rules.
fn external_skills(hub: &Hub, request: &Request) -> Result<Response> {
    hub.store.work(|sql| {
        let daemon = session::daemon(sql, request)?;
        let data = body(request)?;
        let reported = match data.get("skills") {
            Some(JsValue::Array(skills)) => skills.as_slice(),
            _ => &[],
        };
        let user = daemon.user.id.as_str();
        let known = sql.external_skills_of_machine(user, &daemon.machine.id)?;
        let mut seen = HashSet::new();
        let (mut created, mut updated, mut removed) = (Vec::new(), Vec::new(), Vec::new());
        let mut skipped = Vec::new();
        let mut skip = |slug: &str, reason: String| {
            skipped.push(object([("slug", js(slug)), ("reason", js(reason))]));
        };
        for item in reported
            .iter()
            .filter(|item| matches!(item, JsValue::Object(_)))
        {
            let item = Data::new(Some(item));
            let slug = item.string("slug").unwrap_or_default();
            if let Err(error) = catalog_slug(&slug) {
                skip(&slug, error.to_string());
                continue;
            }
            if !seen.insert(slug.clone()) {
                continue;
            }
            let found = Found::read(&slug, &item)?;
            if found.tree_hash.is_empty() || found.path.is_empty() {
                skip(&slug, "faltan tree_hash o source_path".to_owned());
                continue;
            }
            if let Some(skill) = known.iter().find(|skill| skill.slug == slug) {
                if found.update(sql, skill)? {
                    updated.push(js(slug));
                }
                continue;
            }
            if let Some(reason) = taken(sql, user, &slug)? {
                skip(&slug, reason.to_owned());
                continue;
            }
            found.insert(sql, &daemon)?;
            created.push(js(slug));
        }
        for skill in known.iter().filter(|skill| !seen.contains(&skill.slug)) {
            sql.purge_skill(&skill.id)?;
            let detail = object([
                ("slug", js(skill.slug.as_str())),
                ("source_path", js(skill.source_path.as_str())),
            ]);
            note(sql, &daemon, "skill.removed", &skill.id, detail)?;
            removed.push(js(skill.slug.as_str()));
        }
        if [&created, &updated, &removed]
            .iter()
            .any(|list| !list.is_empty())
        {
            sql.policy_changed(Scope::User, user)?;
        }
        ok(object([
            ("created", JsValue::Array(created)),
            ("updated", JsValue::Array(updated)),
            ("removed", JsValue::Array(removed)),
            ("skipped", JsValue::Array(skipped)),
        ]))
    })
}
