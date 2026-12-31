//! Profiles of the projects and the general policy, with what a change does to open work.

use std::collections::HashSet;
use std::sync::Arc;

use hub_contracts::ContractError;
use hub_contracts::assistants::PROFILE;
use hub_js::JsValue;
use hub_store::{Param, Transaction};
use serde_json::{Map, Value, json};

use super::cases::forget_contracts;
use super::clock::local_clock;
use super::portfolio::{
    Binding, Identities, Policy, Within, channel_within_project, column, enroll, read_policy,
};
use crate::data::{js, object};
use crate::error::Result;
use crate::projects::archive::is_archived;
use crate::projects::entities::require_entity;
use crate::sql::{self, flag, jsons, one};
use crate::store::Store;

const ARCHIVED: &str = "Proyecto archivado";
const CHANGED: &str = "Otra sesión cambió los ajustes";
const GENERAL_CHANGED: &str = "Otra sesión cambió los ajustes generales";
const CHANNEL_TAKEN: &str = "El canal ya tiene una secretaría activa";
const CHANNEL_FOREIGN: &str = "Elegí un canal de una conexión Slack habilitada para este proyecto";

fn conflict<T>(message: &'static str) -> Result<T> {
    Err(ContractError::new(409, message).into())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub project: String,
    pub title: String,
    /// A parsed profile.
    pub config: Value,
    pub version: f64,
    pub last_scan: JsValue,
    pub last_error: JsValue,
}

impl Settings {
    pub fn to_js(&self) -> JsValue {
        object([
            ("project_id", JsValue::String(self.project.as_str().into())),
            ("title", JsValue::String(self.title.as_str().into())),
            ("config", js(self.config.clone())),
            ("version", JsValue::Number(self.version)),
            ("last_scan", self.last_scan.clone()),
            ("last_error", self.last_error.clone()),
        ])
    }
}

fn archived(sql: &Transaction<'_>, project: &str) -> Result<bool> {
    let entity = require_entity(sql, project, Some("project"))?;
    let state = entity.data.string("memory_state");
    Ok(state.as_deref() == Some("archived") || is_archived(sql, project)?)
}

/// The profile of a project, enrolling it when it is live and has none.
pub fn settings(sql: &Transaction<'_>, project: &str) -> Result<Settings> {
    let entity = require_entity(sql, project, Some("project"))?;
    let query = "SELECT * FROM assistant_profiles WHERE project_id=$1";
    let mut row = one(sql, query, &[project.into()])?;
    let archived = archived(sql, project)?;
    if row.is_none() && !archived {
        enroll(sql, Some(project))?;
        row = one(sql, query, &[project.into()])?;
    }
    let mut config = match &row {
        Some(row) => column(row, "config")?,
        None => Value::Null,
    };
    if !config.is_object() {
        config = Value::Object(Map::new());
    }
    if archived && let Value::Object(map) = &mut config {
        map.insert("active".to_owned(), Value::Bool(false));
    }
    let read = |name: &str| -> Result<JsValue> {
        Ok(match &row {
            Some(row) => sql::json(row)?.get(name).cloned().unwrap_or(JsValue::Null),
            None => JsValue::Null,
        })
    };
    Ok(Settings {
        project: project.to_owned(),
        title: entity.title,
        config: PROFILE.parse(Some(&config))?,
        version: row
            .as_ref()
            .and_then(|row| row.number("version"))
            .unwrap_or_default(),
        last_scan: read("last_scan")?,
        last_error: read("last_error")?,
    })
}

/// Every live project with whether it is followed and its last review.
pub fn projects(sql: &Transaction<'_>) -> Result<JsValue> {
    let query = "SELECT e.id,e.title,coalesce(p.config->>'active',1) AS active,p.last_scan,p.last_error FROM entities e LEFT JOIN assistant_profiles p ON p.project_id=e.id
      WHERE e.kind='project' AND coalesce(e.data->>'memory_state','')<>'archived' AND e.id NOT IN (SELECT project_id FROM archived_projects) ORDER BY e.title,e.id";
    jsons(&sql.query(query, &[])?)
}

/// Two configurations hold the same text, field by field.
fn differs(a: &Value, b: &Value) -> bool {
    js(a.clone()) != js(b.clone())
}

fn changed_keys(previous: &Value, next: &Value) -> Vec<String> {
    next.as_object()
        .into_iter()
        .flatten()
        .filter(|(key, value)| differs(&previous[key.as_str()], value))
        .map(|(key, _)| key.clone())
        .collect()
}

/// Stores a new profile and settles the cases and the work it affects.
fn apply(
    sql: &Transaction<'_>,
    project: &str,
    previous: &Value,
    config: &Value,
    version: f64,
) -> Result<()> {
    sql.query(
        "UPDATE assistant_profiles SET config=$2,version=version+1,last_scan=NULL,last_error=NULL WHERE project_id=$1",
        &[project.into(), Param::Json(js(config.clone()))],
    )?;
    let changes = changed_keys(previous, config);
    let changes: Vec<&str> = changes.iter().map(String::as_str).collect();
    let active: Param = (config["active"] == Value::Bool(true)).into();
    if changes.contains(&"notion_project") {
        forget_contracts(sql, Some(project))?;
    }
    if changes
        .iter()
        .any(|key| !matches!(*key, "jira_assignee_scope" | "notion_project"))
    {
        sql.query(
            "UPDATE assistant_cases SET state=CASE WHEN $2 AND
        (kind<>'slack' OR EXISTS(SELECT 1 FROM json_each($3) w WHERE w.value->>'channel'=source->>'channel'
          AND w.value->>'connector_id'=source->>'connector_id' AND w.value->>'team'=source->>'team'))
        AND (kind<>'pr' OR source->>'repo' IN (SELECT value FROM json_each($4))) THEN 'open' ELSE 'closed' END,
        draft=NULL,revision=revision+1,fingerprint='',source=json_set(source,'$.refresh',1,'$.deferred',1),updated_at=now()
        WHERE project_id=$1 AND (state='open' OR (state='closed' AND source->>'refresh'=1))",
            &[
                project.into(),
                active.clone(),
                Param::Json(js(config["slack"].clone())),
                Param::Json(js(config["github_repos"].clone())),
            ],
        )?;
        sql.query(
            "DELETE FROM assistant_source_cursors WHERE project_id=$1",
            &[project.into()],
        )?;
    }
    let scope = [
        "repository",
        "files",
        "verify",
        "jira_owner",
        "slack",
        "github_repos",
    ];
    if changes.iter().any(|key| scope.contains(key)) {
        sql.query(
            "UPDATE assistant_work SET state='cancelled',updated_at=now() WHERE project_id=$1 AND state IN ('queued','running','blocked','paused')",
            &[project.into()],
        )?;
    } else {
        sql.query(
            "UPDATE assistant_work SET state=CASE WHEN $2=0 THEN 'paused' WHEN state IN ('paused','running') THEN 'queued' ELSE state END,
        scope=json_set(scope,'$.version',$3),updated_at=now() WHERE project_id=$1 AND state IN ('queued','running','blocked','paused')",
            &[project.into(), active, (version + 1.0).into()],
        )?;
    }
    Ok(())
}

fn channel_key(watch: &Value) -> String {
    let part = |key: &str| watch[key].as_str().unwrap_or_default();
    format!("{}/{}", part("team"), part("channel"))
}

fn watches(config: &Value) -> &[Value] {
    config["slack"].as_array().map_or(&[], Vec::as_slice)
}

type Names = Vec<(String, String, Option<String>)>;

fn known<'a>(names: &'a Names, connector: &str, channel: &str) -> Option<Option<&'a str>> {
    names
        .iter()
        .find(|(c, ch, _)| c == connector && ch == channel)
        .map(|(_, _, name)| name.as_deref())
}

/// Channel names the ownership check of `config` cannot do without.
/// What `work` reads, undoing what it writes: a save that is refused creates no profile.
fn discarded<T>(
    sql: &Transaction<'_>,
    work: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let mut read = None;
    let undone = sql::savepoint(sql, |sql| {
        read = Some(work(sql));
        Err::<(), _>(ContractError::internal().into())
    });
    match read {
        Some(read) => read,
        // The savepoint could not begin.
        None => Err(undone
            .err()
            .unwrap_or_else(|| ContractError::internal().into())),
    }
}

async fn names_needed(
    store: &Store,
    identities: &dyn Identities,
    project: &str,
    config: &Value,
    version: f64,
) -> Result<Names> {
    let (target, asked) = (project.to_owned(), config.clone());
    let pending = sql::write(&store.context.db, move |sql| {
        discarded(sql, |sql| {
            let current = settings(sql, &target)?;
            let mut pending = Vec::new();
            if current.version != version
                || !differs(&current.config, &asked)
                || asked["active"] != Value::Bool(true)
            {
                return Ok(pending);
            }
            for watch in watches(&asked) {
                let (connector, channel) = (
                    watch["connector_id"].as_str().unwrap_or_default(),
                    watch["channel"].as_str().unwrap_or_default(),
                );
                if channel_within_project(sql, &target, connector, channel, None)? == Within::ByName
                {
                    pending.push((connector.to_owned(), channel.to_owned()));
                }
            }
            Ok(pending)
        })
    })
    .await?;
    let mut names = Names::new();
    for (connector, channel) in pending {
        let name = identities.channel_name(&connector, &channel).await?;
        names.push((connector, channel, name));
    }
    Ok(names)
}

/// Returns the stored profile and whether it changed.
pub async fn save(
    store: &Store,
    identities: Arc<dyn Identities>,
    project: &str,
    config: Value,
    version: f64,
) -> Result<(Settings, bool)> {
    let target = project.to_owned();
    store
        .read(move |sql| {
            if is_archived(sql, &target)? || archived(sql, &target)? {
                return conflict(ARCHIVED);
            }
            Ok(())
        })
        .await?;
    let names = names_needed(store, identities.as_ref(), project, &config, version).await?;
    let target = project.to_owned();
    let done = sql::write(&store.context.db, move |sql| {
        let current = settings(sql, &target)?;
        if current.version != version {
            return conflict(CHANGED);
        }
        if !differs(&current.config, &config) {
            return Ok((current, false));
        }
        if config["active"] == Value::Bool(true) {
            let query = "SELECT config FROM assistant_profiles WHERE project_id<>$1 AND config->>'active'=1";
            let mut seen = HashSet::new();
            for row in sql.query(query, &[target.as_str().into()])? {
                seen.extend(watches(&column(&row, "config")?).iter().map(channel_key));
            }
            for watch in watches(&config) {
                if !seen.insert(channel_key(watch)) {
                    return conflict(CHANNEL_TAKEN);
                }
                let connector = watch["connector_id"].as_str().unwrap_or_default();
                let channel = watch["channel"].as_str().unwrap_or_default();
                let name = known(&names, connector, channel);
                if channel_within_project(sql, &target, connector, channel, name)? != Within::Yes {
                    return conflict(CHANNEL_FOREIGN);
                }
            }
        }
        let query = "SELECT source_overrides FROM assistant_profiles WHERE project_id=$1";
        let mut overrides = match one(sql, query, &[target.as_str().into()])? {
            Some(row) => column(&row, "source_overrides")?,
            None => Value::Null,
        };
        if !overrides.is_object() {
            overrides = Value::Object(Map::new());
        }
        if let Value::Object(map) = &mut overrides {
            for key in ["slack", "github_repos", "jira_owner"] {
                if differs(&config[key], &current.config[key]) {
                    map.insert(key.to_owned(), config[key].clone());
                }
            }
        }
        sql.query(
            "UPDATE assistant_profiles SET source_overrides=$2 WHERE project_id=$1",
            &[target.as_str().into(), Param::Json(js(overrides))],
        )?;
        apply(sql, &target, &current.config, &config, version)?;
        Ok((settings(sql, &target)?, true))
    })
    .await?;
    Ok(done)
}

/// What a change of the general policy did besides storing it.
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyChange {
    pub policy: Policy,
    /// Projects whose profile changed.
    pub projects: Vec<String>,
    /// The contracts read from Notion are no longer valid.
    pub contracts: bool,
}

/// `config` is a parsed general policy.
pub fn set_policy(
    sql: &Transaction<'_>,
    config: &Value,
    version: f64,
    now: i64,
) -> Result<PolicyChange> {
    let current = read_policy(sql)?;
    if current.version != version {
        return conflict(GENERAL_CHANGED);
    }
    let keys = changed_keys(&current.config, config);
    let mut done = PolicyChange {
        policy: current.clone(),
        projects: Vec::new(),
        contracts: false,
    };
    if keys.is_empty() {
        return Ok(done);
    }
    let patch: Map<String, Value> = keys
        .iter()
        .filter(|k| *k != "notifications" && *k != "notion_contracts")
        .map(|k| (k.clone(), config[k.as_str()].clone()))
        .collect();
    if keys.iter().any(|k| k == "notion_contracts") {
        done.contracts = true;
        forget_contracts(sql, None)?;
    }
    let stored = json!({ "version": version + 1.0, "config": config });
    sql.query(
        "INSERT INTO assistant_portfolio_policy(singleton,value) VALUES(1,$1) ON CONFLICT(singleton) DO UPDATE SET value=excluded.value",
        &[Param::Json(js(stored))],
    )?;
    let limit = &config["notifications"]["daily_limit"];
    if differs(&current.config["notifications"]["daily_limit"], limit) {
        let zoned = PROFILE.parse(Some(&json!({ "timezone": config["timezone"] })))?;
        let day = local_clock(&zoned, now).ok_or_else(ContractError::internal)?;
        sql.query(
            "UPDATE assistant_notice_days SET capped_at=CASE WHEN presentations>=$2 THEN coalesce(capped_at,last_at) END WHERE local_day=$1",
            &[day.date.into(), limit.as_f64().unwrap_or_default().into()],
        )?;
    }
    let rows = sql.query(
        "SELECT project_id,config,version FROM assistant_profiles",
        &[],
    )?;
    for row in rows {
        let previous = PROFILE.parse(Some(&column(&row, "config")?))?;
        let mut merged = previous.clone();
        if let Value::Object(map) = &mut merged {
            map.extend(patch.clone());
        }
        let next = PROFILE.parse(Some(&merged))?;
        if !differs(&previous, &next) {
            continue;
        }
        let project = sql::text(&row, "project_id");
        let version = row.number("version").unwrap_or_default();
        apply(sql, &project, &previous, &next, version)?;
        done.projects.push(project);
    }
    done.policy = read_policy(sql)?;
    Ok(done)
}

/// Lays the discovered bindings over a profile, unless the profile changed meanwhile. Returns
/// whether it was stored.
pub fn bind(sql: &Transaction<'_>, binding: &Binding) -> Result<bool> {
    let mut merged = binding.previous.clone();
    if let (Value::Object(map), Value::Object(bindings)) = (&mut merged, &binding.bindings) {
        map.extend(bindings.clone());
    }
    let next = PROFILE.parse(Some(&merged))?;
    if !differs(&binding.previous, &next) {
        return Ok(false);
    }
    let query = "SELECT version FROM assistant_profiles WHERE project_id=$1";
    let row = one(sql, query, &[binding.project.as_str().into()])?;
    if row.and_then(|row| row.number("version")) != Some(binding.version) {
        return Ok(false);
    }
    apply(
        sql,
        &binding.project,
        &binding.previous,
        &next,
        binding.version,
    )?;
    Ok(true)
}

/// A project flagged `homebrew` in its data is not followed. `source_overrides.homebrew` records
/// that the flag paused the profile, so one paused by hand stays paused once the flag is gone.
/// Returns the projects whose profile changed.
pub async fn reconcile_homebrew(store: &Store) -> Result<Vec<String>> {
    let query = "SELECT p.project_id,p.config,p.version,coalesce(e.data->>'homebrew',0) IN (1,'true') AS flagged,
        coalesce(p.source_overrides->>'homebrew',0)=1 AS marked
      FROM assistant_profiles p JOIN entities e ON e.id=p.project_id
      WHERE (coalesce(e.data->>'homebrew',0) IN (1,'true') AND p.config->>'active'=1) OR coalesce(p.source_overrides->>'homebrew',0)=1";
    let rows = store.read(move |sql| Ok(sql.query(query, &[])?)).await?;
    let mut changed = Vec::new();
    for row in rows {
        let previous = PROFILE.parse(Some(&column(&row, "config")?))?;
        let flagged = flag(&row, "flagged");
        let active = !flagged;
        let was = previous["active"] == Value::Bool(true);
        if flagged && flag(&row, "marked") && !was {
            continue;
        }
        let project = sql::text(&row, "project_id");
        let version = row.number("version").unwrap_or_default();
        let target = project.clone();
        let stored = sql::write(&store.context.db, move |sql| {
            let query = "SELECT version FROM assistant_profiles WHERE project_id=$1";
            let current = one(sql, query, &[target.as_str().into()])?;
            if current.and_then(|row| row.number("version")) != Some(version) {
                return Ok(false);
            }
            if was != active {
                let mut next = previous.clone();
                if let Value::Object(map) = &mut next {
                    map.insert("active".to_owned(), Value::Bool(active));
                }
                apply(sql, &target, &previous, &next, version)?;
            }
            let query = if active {
                "UPDATE assistant_profiles SET source_overrides=json_remove(source_overrides,'$.homebrew') WHERE project_id=$1"
            } else {
                "UPDATE assistant_profiles SET source_overrides=json_set(source_overrides,'$.homebrew',1) WHERE project_id=$1"
            };
            sql.query(query, &[target.as_str().into()])?;
            Ok(true)
        })
        .await?;
        if stored {
            changed.push(project);
        }
    }
    Ok(changed)
}
