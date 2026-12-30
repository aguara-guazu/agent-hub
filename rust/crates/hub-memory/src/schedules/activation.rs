//! Per-project activation: the standing delegation with its provenance, the channel the person
//! authorized, the repositories and the schedules that feed it. Activating grants no write.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hub_contracts::ContractError;
use hub_contracts::error::{check, issue_field};
use hub_contracts::schema::Failure;
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};

use super::admin::{Admin, Principal};
use super::automation::{DELEGATION, snapshot_delegation};
use super::contract::{AttentionLine, RUN_PROFILE_CLIS, Teams};
use super::daily::close::Automation;
use super::git::{Git, Probe};
use crate::AgentContext;
use crate::agents::chat::Chat;
use crate::agents::room::Asker;
use crate::data::{Data, hash, js, new_id, object, string};
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::sql::{self, json, jsons, one, text};
use crate::store::Store;

const DEFAULT_OBJECTIVE: &str = "Coordinar el seguimiento aprobado del proyecto";
const CHANNELS: &str = "closed_at IS NULL AND scope_key NOT LIKE 'automation:%' AND \
                        kind<>'inter-hub'";
const REPOSITORY_COLUMNS: &str = "id,repo_path,canonical_remote_url,remote_name,default_branch,\
                                  allowed_branches";

/// The chat session of an agent.
#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub channel_id: String,
    /// Closed or removed from its channel.
    pub left: bool,
}

pub trait Sessions: Send + Sync {
    /// `None` when the agent has no session it can be told by.
    fn session<'a>(
        &'a self,
        agent: &'a AgentContext,
        key: Option<&'a str>,
    ) -> Reply<'a, Option<Session>, Error>;
}

impl Sessions for Chat {
    fn session<'a>(
        &'a self,
        agent: &'a AgentContext,
        key: Option<&'a str>,
    ) -> Reply<'a, Option<Session>, Error> {
        let (agent, key) = (agent.clone(), key.map(str::to_owned));
        Box::pin(async move {
            let found = self
                .read(move |room| {
                    let asker = Asker {
                        agent: &agent,
                        key: key.as_deref(),
                    };
                    room.identity(Some(asker))
                })
                .await;
            Ok(found.ok().map(|row| Session {
                id: text(&row, "id"),
                channel_id: text(&row, "channel_id"),
                left: row.text("closed_at").is_some() || row.text("removed_at").is_some(),
            }))
        })
    }
}

/// Who activates: an agent declaring the instruction of the person, or the owner from the app.
#[derive(Clone, Debug)]
pub enum Activator {
    Agent(AgentContext, Option<String>),
    Human(String),
}

#[derive(Clone, Debug)]
pub struct Activation {
    pub project_id: String,
    pub enabled: bool,
    pub delegation: Option<JsValue>,
    /// Exact words of the person; an agent has to give them.
    pub instruction: Option<String>,
    /// `name` and `objective` of the channel the person authorized with the activation.
    pub channel: Option<JsValue>,
    /// The channel the owner picked; an agent's is that of its session.
    pub channel_id: Option<String>,
    /// The outer `None` is a version not told; the inner one a project not activated.
    pub expected_version: Option<Option<f64>>,
}

/// A repository as it is asked for.
#[derive(Clone, Debug)]
pub struct Requested {
    pub repo_path: String,
    pub remote_name: Option<String>,
    pub allowed_branches: Vec<String>,
}

/// A repository with the destination and default branch the Hub resolved.
struct Resolved {
    repo_path: String,
    url: String,
    remote: String,
    default_branch: String,
    allowed: Vec<String>,
}

#[derive(Clone)]
pub struct Activations {
    pub store: Store,
    pub sessions: Arc<dyn Sessions>,
    pub teams: Option<Arc<dyn Teams>>,
    pub admin: Admin,
    pub git: Arc<dyn Git>,
}

fn refused(status: u16, code: &str, message: impl Into<String>) -> Error {
    Error::Refused(ContractError::coded(status, message, code))
}

fn located(
    status: u16,
    code: &str,
    message: impl Into<String>,
    field: &str,
    reason: Option<&str>,
) -> Error {
    let mut error = ContractError::coded(status, message, code);
    error.field = Some(field.to_owned());
    error.reason = reason.map(str::to_owned);
    Error::Refused(error)
}

fn require(passed: bool, message: &str, status: u16) -> Result<()> {
    Ok(check(passed, message, status)?)
}

fn not_a_run(agent: &AgentContext, message: &str) -> Result<()> {
    require(
        !RUN_PROFILE_CLIS.contains(&agent.cli_kind.as_str()),
        message,
        403,
    )
}

fn list(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

fn field(value: &JsValue, name: &str) -> String {
    string(value.get(name)).unwrap_or_default()
}

fn or_null(value: &JsValue, name: &str) -> JsValue {
    value.get(name).cloned().unwrap_or(JsValue::Null)
}

fn strings(values: &[String]) -> JsValue {
    JsValue::Array(values.iter().map(|value| js(value.as_str())).collect())
}

/// The canonical path without the verbatim prefix of Windows.
fn real_path(path: &str) -> Option<String> {
    let path = std::fs::canonicalize(path).ok()?;
    let path = path.to_str()?;
    Some(path.strip_prefix(r"\\?\").unwrap_or(path).to_owned())
}

fn remote_name(name: &str) -> bool {
    let plain = |letter: char| letter.is_ascii_alphanumeric() || "._-".contains(letter);
    name.chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && name.chars().all(plain)
        && name.len() <= 64
}

fn branch_name(name: &str) -> bool {
    let plain = |letter: char| letter.is_ascii_alphanumeric() || "._/-".contains(letter);
    !name.is_empty()
        && !name.starts_with(['/', '-'])
        && name.chars().all(plain)
        && name.len() <= 200
}

fn well_formed(branch: &str) -> bool {
    branch_name(branch)
        && !branch.contains("..")
        && !branch.ends_with('/')
        && !branch.ends_with(".lock")
}

/// An exact branch or `prefix/*`, never the default branch nor a bare wildcard.
fn branch_pattern(pattern: &str, default_branch: &str, at: &str) -> Result<()> {
    let exact = pattern.strip_suffix("/*").unwrap_or(pattern);
    if !well_formed(exact) || exact.contains('*') || exact == "HEAD" {
        let message = format!("El patrón de rama {pattern} no es válido.");
        let reason = Some("pattern_invalid");
        return Err(located(422, "branch_invalid", message, at, reason));
    }
    let prefix = pattern
        .strip_suffix('*')
        .filter(|_| pattern.ends_with("/*"));
    if pattern == default_branch || prefix.is_some_and(|prefix| default_branch.starts_with(prefix))
    {
        let message = "Los patrones no pueden incluir la rama principal del repositorio.";
        let reason = Some("pattern_default_branch");
        return Err(located(422, "branch_invalid", message, at, reason));
    }
    Ok(())
}

fn allows(patterns: &[JsValue], branch: &str) -> bool {
    patterns.iter().any(|pattern| {
        let pattern = string(Some(pattern)).unwrap_or_default();
        match pattern
            .strip_suffix('*')
            .filter(|_| pattern.ends_with("/*"))
        {
            Some(prefix) => branch.starts_with(prefix) && branch.len() >= pattern.len(),
            None => pattern == branch,
        }
    })
}

/// Whether a remote is https or ssh and carries no credentials.
fn safe_remote(url: &str) -> bool {
    if url
        .chars()
        .any(|letter| letter.is_whitespace() || letter.is_ascii_control())
        || url.starts_with('-')
    {
        return false;
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        let named = scheme.starts_with(|first: char| first.is_ascii_alphabetic());
        let authority = rest.split('/').next().unwrap_or_default();
        let secret = authority
            .split_once('@')
            .is_some_and(|(user, _)| user.contains(':'));
        if named && secret {
            return false;
        }
    }
    if url.starts_with("https://") || url.starts_with("ssh://") {
        return true;
    }
    let part = |text: &str, extra: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|letter| letter.is_ascii_alphanumeric() || extra.contains(letter))
    };
    url.split_once('@').is_some_and(|(user, rest)| {
        rest.split_once(':').is_some_and(|(host, path)| {
            part(user, "._-") && part(host, ".-") && !path.is_empty() && !path.starts_with("//")
        })
    })
}

fn default_branch(symref: &str) -> Option<String> {
    symref.lines().find_map(|line| {
        let branch = line
            .strip_prefix("ref: refs/heads/")?
            .strip_suffix("\tHEAD")?;
        let whole = !branch.is_empty() && !branch.contains(char::is_whitespace);
        whole.then(|| branch.to_owned())
    })
}

fn remote_tip(listed: &str) -> Option<String> {
    listed.lines().find_map(|line| {
        let (sha, reference) = line.split_once('\t')?;
        let hex = |letter: char| matches!(letter, '0'..='9' | 'a'..='f');
        let known = (40..=64).contains(&sha.len()) && sha.chars().all(hex);
        (known && reference.starts_with("refs/heads/")).then(|| sha.to_owned())
    })
}

fn project(sql: &Transaction<'_>, id: &str) -> Result<Row> {
    let query = "SELECT id,title FROM entities WHERE id=$1 AND kind='project'";
    one(sql, query, &[id.into()])?
        .ok_or_else(|| refused(404, "project_not_found", "El proyecto no existe."))
}

fn repositories(sql: &Transaction<'_>, project: &str) -> Result<Vec<JsValue>> {
    let query = format!(
        "SELECT {REPOSITORY_COLUMNS} FROM project_repositories WHERE project_id=$1 ORDER BY \
         created_at,id"
    );
    let rows = sql.query(&query, &[project.into()])?;
    rows.iter().map(json).collect()
}

/// The digest of the ids a screen was showing.
fn repositories_digest(repositories: &[JsValue]) -> String {
    let mut ids: Vec<String> = repositories
        .iter()
        .map(|entry| field(entry, "id"))
        .collect();
    ids.sort();
    hash(&object([("ids", strings(&ids))]))
}

/// The version in force with its stored document.
fn current_delegation(sql: &Transaction<'_>, project: &str) -> Result<Option<(f64, JsValue)>> {
    let query = "SELECT d.version,d.document FROM project_automation a JOIN project_delegations d \
                 ON d.project_id=a.project_id AND d.version=a.delegation_version WHERE \
                 a.project_id=$1 AND a.enabled=1 AND d.revoked_at IS NULL";
    let Some(row) = one(sql, query, &[project.into()])? else {
        return Ok(None);
    };
    let document = row.json("document")?.cloned().unwrap_or(JsValue::Null);
    Ok(Some((row.number("version").unwrap_or_default(), document)))
}

fn enabled(row: Option<&Row>) -> bool {
    row.and_then(|row| row.number("enabled"))
        .is_some_and(|flag| flag != 0.0)
}

fn view(sql: &Transaction<'_>, id: &str) -> Result<Data> {
    project(sql, id)?;
    let automation = one(
        sql,
        "SELECT enabled,delegation_version,channel_id,coordinator_session_id FROM \
         project_automation WHERE project_id=$1",
        &[id.into()],
    )?;
    let versions = sql.query(
        "SELECT version,document,digest,approval_source,instruction,created_at,revoked_at FROM \
         project_delegations WHERE project_id=$1 ORDER BY version DESC LIMIT 10",
        &[id.into()],
    )?;
    let versions: Vec<JsValue> = versions.iter().map(json).collect::<Result<_>>()?;
    let in_force = automation
        .as_ref()
        .filter(|row| enabled(Some(row)))
        .and_then(|row| row.number("delegation_version"));
    let current = in_force.and_then(|wanted| {
        versions.iter().find(|row| {
            let version = row.get("version");
            version == Some(&JsValue::Number(wanted)) && or_null(row, "revoked_at") == JsValue::Null
        })
    });
    let stored = current.and_then(|row| row.get("document"));
    let picked = automation.as_ref().and_then(|row| row.text("channel_id"));
    let channel = match picked {
        Some(channel) => {
            let query = format!(
                "SELECT id,name FROM chat_channels WHERE id=$1 AND project_id=$2 AND {CHANNELS}"
            );
            one(sql, &query, &[channel.into(), id.into()])?
                .map(|row| json(&row))
                .transpose()?
        }
        None => None,
    };
    let authorized = stored.and_then(|stored| stored.get("channel")).cloned();
    let repositories = repositories(sql, id)?;
    let delegation = current.zip(stored).map(|(row, stored)| {
        let ids = list(stored.get("repositories")).iter();
        let ids: Vec<String> = ids.map(|entry| field(entry, "repo_id")).collect();
        let mut document = Data::new(Some(stored));
        document.remove("repositories");
        document.remove("channel");
        document.put("repository_ids".into(), strings(&ids));
        object([
            ("version", or_null(row, "version")),
            ("digest", or_null(row, "digest")),
            ("approval_source", or_null(row, "approval_source")),
            ("instruction", or_null(row, "instruction")),
            ("created_at", or_null(row, "created_at")),
            ("revoked_at", JsValue::Null),
            ("document", document.into_value()),
        ])
    });
    let candidates = sql.query(
        &format!(
            "SELECT id,name FROM chat_channels WHERE project_id=$1 AND {CHANNELS} ORDER BY name,id"
        ),
        &[id.into()],
    )?;
    let ready = authorized.is_some()
        && channel.is_some()
        && automation
            .as_ref()
            .is_some_and(|row| row.text("coordinator_session_id").is_some());
    let coordinator = match (current.is_some(), ready) {
        (false, _) => "disabled",
        (true, true) => "ready",
        (true, false) => "no_channel",
    };
    let history = versions.iter().map(|row| {
        object([
            ("version", or_null(row, "version")),
            ("digest", or_null(row, "digest")),
            ("approval_source", or_null(row, "approval_source")),
            ("created_at", or_null(row, "created_at")),
            ("revoked_at", or_null(row, "revoked_at")),
        ])
    });
    let mut told = Data::default();
    let mut put = |key: &str, value: JsValue| told.put(key.into(), value);
    put("project_id", js(id));
    put("enabled", JsValue::Bool(current.is_some()));
    put("delegation", delegation.unwrap_or(JsValue::Null));
    let automation_channel = channel.as_ref().and(authorized);
    let channel = channel.filter(|_| current.is_some());
    put("channel", channel.unwrap_or(JsValue::Null));
    put(
        "automation_channel",
        automation_channel.unwrap_or(JsValue::Null),
    );
    put("channel_candidates", jsons(&candidates)?);
    put("coordinator", js(coordinator));
    let digest = repositories_digest(&repositories);
    put("repositories", JsValue::Array(repositories));
    put("repositories_digest", js(digest));
    put("history", JsValue::Array(history.collect()));
    Ok(told)
}

/// What an activation reads before writing.
struct Standing {
    title: String,
    latest: Option<JsValue>,
    current: Option<f64>,
}

fn standing(sql: &Transaction<'_>, id: &str) -> Result<Standing> {
    let title = text(&project(sql, id)?, "title");
    let automation = one(
        sql,
        "SELECT enabled,delegation_version,channel_id FROM project_automation WHERE project_id=$1",
        &[id.into()],
    )?;
    let latest = one(
        sql,
        "SELECT version,document,revoked_at FROM project_delegations WHERE project_id=$1 ORDER BY \
         version DESC LIMIT 1",
        &[id.into()],
    )?;
    let latest = latest.as_ref().map(json).transpose()?;
    let pointed = automation
        .as_ref()
        .filter(|row| enabled(Some(row)))
        .and_then(|row| row.number("delegation_version"));
    let current = latest.as_ref().and_then(|row| {
        let revoked = or_null(row, "revoked_at") != JsValue::Null;
        let version = row.get("version")?;
        pointed.filter(|&wanted| !revoked && *version == JsValue::Number(wanted))
    });
    Ok(Standing {
        title,
        latest,
        current,
    })
}

fn saved(sql: &Transaction<'_>, project: &str, entry: &Resolved) -> Result<JsValue> {
    sql.query(
        "INSERT INTO project_repositories(id,project_id,repo_path,canonical_remote_url,\
         remote_name,default_branch,allowed_branches) VALUES($1,$2,$3,$4,$5,$6,$7) ON \
         CONFLICT(project_id,repo_path) DO UPDATE SET \
         canonical_remote_url=excluded.canonical_remote_url,remote_name=excluded.remote_name,\
         default_branch=excluded.default_branch,allowed_branches=excluded.allowed_branches",
        &[
            new_id().into(),
            project.into(),
            entry.repo_path.as_str().into(),
            entry.url.as_str().into(),
            entry.remote.as_str().into(),
            entry.default_branch.as_str().into(),
            Param::Json(strings(&entry.allowed)),
        ],
    )?;
    let query = format!(
        "SELECT {REPOSITORY_COLUMNS} FROM project_repositories WHERE project_id=$1 AND \
         repo_path=$2"
    );
    let row = one(
        sql,
        &query,
        &[project.into(), entry.repo_path.as_str().into()],
    )?;
    row.as_ref().map_or(Ok(JsValue::Null), json)
}

/// The paths the delegation in force references.
fn delegated_paths(sql: &Transaction<'_>, project: &str) -> Result<Vec<String>> {
    let Some((_, document)) = current_delegation(sql, project)? else {
        return Ok(Vec::new());
    };
    let entries = list(document.get("repositories")).iter();
    Ok(entries.map(|entry| field(entry, "repo_path")).collect())
}

impl Activations {
    /// The reading side of the delegations, for whoever must not hold the whole of this.
    pub fn delegated(&self) -> Delegated {
        Delegated {
            store: self.store.clone(),
            git: self.git.clone(),
        }
    }

    async fn transaction<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        sql::write(&self.store.context.db, work).await
    }

    pub async fn view(&self, project: &str) -> Result<JsValue> {
        let id = project.to_owned();
        let told = self.transaction(move |sql| view(sql, &id)).await?;
        Ok(told.into_value())
    }

    /// The channel an activation is anchored to; never one of another project.
    async fn source_channel(
        &self,
        activator: &Activator,
        project: &str,
        picked: Option<&str>,
    ) -> Result<Option<String>> {
        let channel = match activator {
            Activator::Human(_) => picked.map(str::to_owned),
            Activator::Agent(agent, key) => {
                let found = self.sessions.session(agent, key.as_deref()).await?;
                found
                    .filter(|session| !session.left)
                    .map(|session| session.channel_id)
            }
        };
        let Some(channel) = channel.filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        let params: [Param; 2] = [channel.as_str().into(), project.into()];
        let open = self
            .transaction(move |sql| {
                let query = format!(
                    "SELECT id FROM chat_channels WHERE id=$1 AND project_id=$2 AND {CHANNELS}"
                );
                Ok(one(sql, &query, &params)?.is_some())
            })
            .await?;
        // An agent in an unrelated channel activates without coordinator.
        if !open && matches!(activator, Activator::Human(_)) {
            let message = "El canal elegido no está autorizado para este proyecto.";
            return Err(located(
                422,
                "channel_not_authorized",
                message,
                "channel_id",
                None,
            ));
        }
        Ok(open.then_some(channel))
    }

    pub async fn activate(&self, activator: Activator, input: Activation) -> Result<JsValue> {
        if let Activator::Agent(agent, _) = &activator {
            not_a_run(agent, "Un run no administra la activación de proyectos.")?;
        }
        let id = input.project_id.clone();
        let found = self.transaction(move |sql| standing(sql, &id)).await?;
        let actor = match &activator {
            Activator::Agent(agent, _) => format!("agent:{}", agent.agent_id),
            Activator::Human(user) => user.clone(),
        };
        let instruction = input.instruction.as_deref().map(str::trim);
        if let Activator::Agent(..) = activator {
            require(
                instruction.is_some_and(|words| !words.is_empty()),
                "La activación por un agente requiere la frase textual de la persona.",
                422,
            )?;
            // The instruction cannot be verified, so the state in force has to have been read.
            require(
                input.expected_version.is_some(),
                "La activación por un agente exige expected_version: léelo con \
                 memory_project_automation_status (null si el proyecto no está activado).",
                422,
            )?;
        }
        if input
            .expected_version
            .is_some_and(|expected| expected != found.current)
        {
            let message = "La activación cambió desde que se leyó; vuelve a cargarla.";
            return Err(refused(409, "stale_version", message));
        }
        if !input.enabled {
            return self
                .deactivate(&input.project_id, actor, found.current)
                .await;
        }

        let document = self.document(input.delegation.as_ref())?;
        let source = self
            .source_channel(&activator, &input.project_id, input.channel_id.as_deref())
            .await?;
        let human = matches!(activator, Activator::Human(_));
        let authorized = source.as_ref().and_then(|_| {
            let fallback = || {
                let name = format!("Automatización: {}", found.title);
                let name = JsValue::String(crate::data::head(&name, 200));
                object([("name", name), ("objective", js(DEFAULT_OBJECTIVE))])
            };
            input.channel.clone().or_else(|| human.then(fallback))
        });
        let id = input.project_id.clone();
        let snapshots = self.transaction(move |sql| repositories(sql, &id)).await?;
        let snapshots: Vec<JsValue> = snapshots
            .iter()
            .map(|entry| {
                let mut snapshot = Data::default();
                snapshot.put("repo_id".into(), or_null(entry, "id"));
                let mut rest = Data::new(Some(entry));
                rest.remove("id");
                snapshot.assign(rest.value());
                snapshot.into_value()
            })
            .collect();
        let latest_version = found
            .latest
            .as_ref()
            .and_then(|row| match row.get("version") {
                Some(JsValue::Number(version)) => Some(*version),
                _ => None,
            });
        let version = latest_version.unwrap_or(0.0) + 1.0;
        let snapshot = snapshot_delegation(
            &input.project_id,
            version,
            &document,
            &snapshots,
            authorized.as_ref(),
        )?;
        let previous = found.latest.as_ref().and_then(|row| row.get("document"));
        let unchanged = found.current.is_some()
            && previous.is_some_and(|previous| hash(previous) == hash(&snapshot.document));
        let replaced = found.current.is_some() && !unchanged;
        let reactivated = found.current.is_none();

        let words = match human {
            true => None,
            false => instruction.map(str::to_owned),
        };
        let (id, source_id) = (input.project_id.clone(), source.clone());
        self.transaction(move |sql| {
            if !unchanged {
                sql.query(
                    "UPDATE project_delegations SET revoked_at=now() WHERE project_id=$1 AND \
                     revoked_at IS NULL",
                    &[id.as_str().into()],
                )?;
                let source = if human {
                    "owner_ui"
                } else {
                    "coordinator_declaration"
                };
                sql.query(
                    "INSERT INTO project_delegations(project_id,version,document,digest,\
                     approval_source,instruction,created_by_user) VALUES($1,$2,$3,$4,$5,$6,$7)",
                    &[
                        id.as_str().into(),
                        version.into(),
                        Param::Json(snapshot.document),
                        snapshot.digest.into(),
                        source.into(),
                        words.into(),
                        actor.as_str().into(),
                    ],
                )?;
            }
            let pointed = match unchanged {
                true => latest_version.unwrap_or_default(),
                false => version,
            };
            sql.query(
                "INSERT INTO project_automation(project_id,enabled,delegation_version,channel_id,\
                 coordinator_session_id,updated_at,updated_by_user) \
                 VALUES($1,1,$2,$3,NULL,now(),$4) ON CONFLICT(project_id) DO UPDATE SET \
                 enabled=1,delegation_version=excluded.delegation_version,\
                 channel_id=excluded.channel_id,updated_at=now(),\
                 updated_by_user=excluded.updated_by_user,coordinator_session_id=CASE WHEN $5=1 \
                 THEN project_automation.coordinator_session_id ELSE NULL END",
                &[
                    id.as_str().into(),
                    pointed.into(),
                    source_id.into(),
                    actor.as_str().into(),
                    Param::Integer(unchanged.into()),
                ],
            )?;
            Ok(())
        })
        .await?;

        let project = input.project_id.as_str();
        let mut plans = no_plans();
        if let Some(teams) = &self.teams {
            if replaced {
                let reason = "La delegación del proyecto fue reemplazada.";
                plans = teams.close_derived(Some(project), reason).await?;
            }
            if replaced || reactivated {
                teams.stop_leading(project).await?;
            }
        }
        let mut coordinator = "no_channel";
        if let (Some(_), Some(_), Some(teams)) = (&authorized, &source, &self.teams) {
            coordinator = match teams.lead(project).await {
                Ok(()) => "ready",
                Err(_) => "unavailable",
            };
        }
        let id = input.project_id.clone();
        let mut told = self.transaction(move |sql| view(sql, &id)).await?;
        told.put("changed".into(), JsValue::Bool(!unchanged));
        told.put("plans".into(), plans);
        told.put("coordinator_state".into(), js(coordinator));
        let schedules = self
            .ensure_schedules(&activator, project, &found.title)
            .await;
        told.put("schedules".into(), JsValue::Array(schedules));
        Ok(told.into_value())
    }

    fn document(&self, sent: Option<&JsValue>) -> Result<JsValue> {
        let sent = sent.map(JsValue::to_serde);
        DELEGATION
            .parse(sent.as_ref())
            .map(|parsed| JsValue::from(&parsed))
            .map_err(|failure| {
                let field = match &failure {
                    Failure::Invalid(issues) => issue_field(issues, Some("document")),
                    Failure::Thrown(_) => None,
                };
                let mut error = ContractError::coded(
                    422,
                    "El documento de delegación no es válido.",
                    "invalid_document",
                );
                error.field = field;
                Error::Refused(error)
            })
    }

    async fn deactivate(
        &self,
        project: &str,
        actor: String,
        current: Option<f64>,
    ) -> Result<JsValue> {
        let id = project.to_owned();
        self.transaction(move |sql| {
            sql.query(
                "UPDATE project_delegations SET revoked_at=now() WHERE project_id=$1 AND \
                 revoked_at IS NULL",
                &[id.as_str().into()],
            )?;
            sql.query(
                "INSERT INTO project_automation(project_id,enabled,delegation_version,channel_id,\
                 coordinator_session_id,updated_at,updated_by_user) \
                 VALUES($1,0,NULL,NULL,NULL,now(),$2) ON CONFLICT(project_id) DO UPDATE SET \
                 enabled=0,delegation_version=NULL,channel_id=NULL,updated_at=now(),\
                 updated_by_user=excluded.updated_by_user",
                &[id.as_str().into(), actor.into()],
            )?;
            Ok(())
        })
        .await?;
        let mut plans = no_plans();
        if let Some(teams) = &self.teams {
            if current.is_some() {
                plans = teams
                    .close_derived(Some(project), "Proyecto desactivado.")
                    .await?;
            }
            teams.stop_leading(project).await?;
        }
        let id = project.to_owned();
        let mut told = self.transaction(move |sql| view(sql, &id)).await?;
        told.put("changed".into(), JsValue::Bool(current.is_some()));
        told.put("plans".into(), plans);
        told.put("coordinator_state".into(), js("no_channel"));
        told.put("schedules".into(), JsValue::Array(Vec::new()));
        Ok(told.into_value())
    }

    /// Brief and close are of the owner and the status runs before the brief. Existing ones are
    /// reused and a cancellation of the person stays.
    async fn ensure_schedules(
        &self,
        activator: &Activator,
        project: &str,
        title: &str,
    ) -> Vec<JsValue> {
        let principal = match activator {
            Activator::Agent(agent, _) => Principal::Agent(agent.clone()),
            Activator::Human(user) => Principal::Human(user.clone()),
        };
        let status = format!("Estado · {title}");
        let wanted = [
            ("project_status", status.as_str(), "07:50", Some(project)),
            ("daily_brief", "Brief diario", "08:00", None),
            ("daily_close", "Cierre del día", "17:30", None),
        ];
        let mut outcomes = Vec::new();
        for (template, title, time, project) in wanted {
            let weekdays = JsValue::Array((1..=5).map(js).collect());
            let recurrence = object([
                ("type", js("daily")),
                ("time", js(time)),
                ("weekdays", weekdays),
            ]);
            let mut input = Data::default();
            input.put("template".into(), js(template));
            input.put("title".into(), js(title));
            input.put("instructions".into(), js(""));
            input.put("params".into(), object::<0>([]));
            if let Some(project) = project {
                input.put("project_id".into(), js(project));
            }
            input.put("recurrence".into(), recurrence);
            let delivery = JsValue::Array(vec![js("hub_inbox"), js("app_window")]);
            input.put("delivery".into(), delivery);
            input.put("request_id".into(), js(new_id()));
            let created = self
                .admin
                .create(principal.clone(), input.into_value())
                .await;
            let mut outcome = Data::default();
            outcome.put("template".into(), js(template));
            match created {
                Ok(answer) => {
                    outcome.put("state".into(), js("created"));
                    let schedule = answer.get("schedule");
                    let id = schedule.and_then(|schedule| schedule.get("id"));
                    let id = id.cloned().unwrap_or(JsValue::Null);
                    outcome.put("schedule_id".into(), id);
                }
                Err(error) => {
                    let code = match error {
                        Error::Refused(error) => error.code,
                        _ => None,
                    };
                    let state = match code.as_deref() {
                        Some("duplicate_target") => "reused",
                        Some("schedule_constrained") => "constrained",
                        Some("template_unknown" | "params_invalid") => "unavailable",
                        _ => "failed",
                    };
                    outcome.put("state".into(), js(state));
                    if let Some(code) = code {
                        outcome.put("code".into(), js(code));
                    }
                }
            }
            outcomes.push(outcome.into_value());
        }
        outcomes
    }

    async fn probe(&self, args: &[&str], directory: &Path) -> Result<Probe> {
        self.git.run(args, directory).await
    }

    /// The Hub resolves destination and default branch; the client gives a path, a remote name and
    /// branch patterns. Nothing is written.
    async fn resolve(&self, entry: &Requested) -> Result<Resolved> {
        let remote = entry.remote_name.clone().unwrap_or_else(|| "origin".into());
        let unusable = |message: &str, at: &str, reason: &str| {
            located(422, "repository_unavailable", message, at, Some(reason))
        };
        if !remote_name(&remote) {
            let message = "Nombre de remoto inválido.";
            let reason = Some("remote_name_invalid");
            return Err(located(
                422,
                "remote_not_allowed",
                message,
                "remote_name",
                reason,
            ));
        }
        if !Path::new(&entry.repo_path).is_absolute() {
            let message = "repo_path debe ser una ruta absoluta.";
            return Err(unusable(message, "repo_path", "path_not_absolute"));
        }
        let Some(repo) = real_path(&entry.repo_path) else {
            let message = "El repositorio no existe en esta computadora.";
            return Err(unusable(message, "repo_path", "path_not_found"));
        };
        let directory = PathBuf::from(&repo);
        let top = self
            .probe(&["rev-parse", "--show-toplevel"], &directory)
            .await?;
        if top.code != Some(0) || real_path(top.stdout.trim()).as_deref() != Some(repo.as_str()) {
            let message = "repo_path debe ser la raíz del repositorio.";
            return Err(unusable(message, "repo_path", "path_not_repository_root"));
        }
        let mut destinations = Vec::new();
        for push in [false, true] {
            let mut args = vec!["remote", "get-url"];
            if push {
                args.push("--push");
            }
            args.extend(["--all", remote.as_str()]);
            let found = self.probe(&args, &directory).await?;
            let lines = found.stdout.split('\n').map(str::trim);
            let urls: Vec<String> = match found.code {
                Some(0) => lines
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect(),
                _ => Vec::new(),
            };
            destinations.push(urls);
        }
        let single = destinations[0].len() == 1 && destinations[0] == destinations[1];
        let Some(url) = destinations
            .pop()
            .and_then(|mut urls| urls.pop())
            .filter(|_| single)
        else {
            let message = "El remoto no tiene un único destino de push verificable.";
            let reason = Some("remote_ambiguous");
            return Err(located(
                422,
                "remote_not_allowed",
                message,
                "repo_path",
                reason,
            ));
        };
        if !safe_remote(&url) {
            let message = "El remoto debe usar https o ssh y no puede llevar credenciales.";
            let reason = Some("remote_insecure");
            return Err(located(
                422,
                "remote_not_allowed",
                message,
                "repo_path",
                reason,
            ));
        }
        let listed = self
            .probe(
                &["ls-remote", "--symref", &url, "HEAD"],
                &std::env::temp_dir(),
            )
            .await?;
        let head = (listed.code == Some(0))
            .then(|| default_branch(&listed.stdout))
            .flatten();
        let Some(head) = head else {
            let message = "No se pudo determinar la rama principal del remoto.";
            return Err(unusable(message, "repo_path", "default_branch_unknown"));
        };
        if entry.allowed_branches.is_empty() {
            let message = "Cada repositorio necesita al menos una rama permitida.";
            let reason = Some("branches_required");
            return Err(located(
                422,
                "branch_invalid",
                message,
                "allowed_branches",
                reason,
            ));
        }
        let mut allowed: Vec<String> = Vec::new();
        for (index, pattern) in entry.allowed_branches.iter().enumerate() {
            branch_pattern(pattern, &head, &format!("allowed_branches.{index}"))?;
            if !allowed.contains(pattern) {
                allowed.push(pattern.clone());
            }
        }
        Ok(Resolved {
            repo_path: repo,
            url,
            remote,
            default_branch: head,
            allowed,
        })
    }

    async fn require_project(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.transaction(move |sql| project(sql, &id).map(drop))
            .await
    }

    async fn store_repository(&self, project: &str, resolved: Resolved) -> Result<JsValue> {
        let id = project.to_owned();
        let row = self
            .transaction(move |sql| saved(sql, &id, &resolved))
            .await?;
        Ok(object([("repository", row)]))
    }

    /// Adds one repository, or refreshes the one of the same path.
    pub async fn add_repository(&self, project: &str, requested: Requested) -> Result<JsValue> {
        self.require_project(project).await?;
        let resolved = self.resolve(&requested).await?;
        self.store_repository(project, resolved).await
    }

    /// Changes the remote or the allowed branches; the path never changes.
    pub async fn update_repository(
        &self,
        project: &str,
        repository: &str,
        remote: Option<String>,
        allowed_branches: Vec<String>,
    ) -> Result<JsValue> {
        self.require_project(project).await?;
        let params: [Param; 2] = [repository.into(), project.into()];
        let current = self
            .transaction(move |sql| {
                let query = "SELECT repo_path,remote_name FROM project_repositories WHERE id=$1 \
                             AND project_id=$2";
                one(sql, query, &params)
            })
            .await?
            .ok_or_else(|| {
                let message = "El repositorio no pertenece al proyecto.";
                refused(404, "repository_unavailable", message)
            })?;
        let requested = Requested {
            repo_path: text(&current, "repo_path"),
            remote_name: remote.or_else(|| current.text("remote_name").map(str::to_owned)),
            allowed_branches,
        };
        let resolved = self.resolve(&requested).await?;
        self.store_repository(project, resolved).await
    }

    /// A repository of the delegation in force stays.
    pub async fn remove_repository(&self, project: &str, repository: &str) -> Result<JsValue> {
        self.require_project(project).await?;
        let (id, entry) = (project.to_owned(), repository.to_owned());
        self.transaction(move |sql| {
            let query = "SELECT repo_path FROM project_repositories WHERE id=$1 AND project_id=$2";
            let row = one(sql, query, &[entry.as_str().into(), id.as_str().into()])?;
            let row = row.ok_or_else(|| {
                let message = "El repositorio no pertenece al proyecto.";
                refused(404, "repository_unavailable", message)
            })?;
            if delegated_paths(sql, &id)?.contains(&text(&row, "repo_path")) {
                let message = "El repositorio pertenece a la delegación vigente; desactiva o \
                               cambia la delegación primero.";
                return Err(refused(409, "repository_in_use", message));
            }
            let query = "DELETE FROM project_repositories WHERE id=$1";
            sql.query(query, &[entry.as_str().into()])?;
            Ok(())
        })
        .await?;
        Ok(object([("removed", js(repository))]))
    }

    /// Replaces the list, only against the digest of the one the caller saw.
    pub async fn replace_repositories(
        &self,
        project: &str,
        requested: Vec<Requested>,
        expected_digest: &str,
    ) -> Result<JsValue> {
        self.require_project(project).await?;
        let id = project.to_owned();
        let known = self.transaction(move |sql| repositories(sql, &id)).await?;
        if repositories_digest(&known) != expected_digest {
            let message = "La lista de repositorios cambió desde que se leyó; vuelve a cargarla.";
            return Err(refused(409, "stale_repositories", message));
        }
        let mut resolved = Vec::new();
        for entry in &requested {
            resolved.push(self.resolve(entry).await?);
        }
        let mut paths: Vec<String> = Vec::new();
        for entry in &resolved {
            if !paths.contains(&entry.repo_path) {
                paths.push(entry.repo_path.clone());
            }
        }
        require(
            paths.len() == resolved.len(),
            "Hay repositorios repetidos.",
            422,
        )?;
        let id = project.to_owned();
        let listed = self
            .transaction(move |sql| {
                if delegated_paths(sql, &id)?
                    .iter()
                    .any(|path| !paths.contains(path))
                {
                    let message = "Un repositorio de la delegación vigente no puede quitarse; \
                                   desactiva o cambia la delegación primero.";
                    return Err(refused(409, "repository_in_use", message));
                }
                for entry in &resolved {
                    saved(sql, &id, entry)?;
                }
                let mut params: Vec<Param> = vec![id.as_str().into()];
                params.extend(paths.iter().map(|path| Param::from(path.as_str())));
                let marks: Vec<String> =
                    (0..paths.len()).map(|at| format!("${}", at + 2)).collect();
                let kept = match paths.is_empty() {
                    true => String::new(),
                    false => format!(" AND repo_path NOT IN ({})", marks.join(",")),
                };
                let query = format!("DELETE FROM project_repositories WHERE project_id=$1{kept}");
                sql.query(&query, &params)?;
                repositories(sql, &id)
            })
            .await?;
        Ok(object([("repositories", JsValue::Array(listed))]))
    }

    /// The local branches of a repository of the project.
    pub async fn branches(&self, project: &str, repo_path: &str) -> Result<JsValue> {
        self.require_project(project).await?;
        let params: [Param; 2] = [project.into(), repo_path.into()];
        let repository = self
            .transaction(move |sql| {
                let query = "SELECT repo_path,default_branch FROM project_repositories WHERE \
                             project_id=$1 AND repo_path=$2";
                one(sql, query, &params)
            })
            .await?
            .ok_or_else(|| {
                let message = "El repositorio no pertenece al proyecto.";
                refused(404, "repository_unavailable", message)
            })?;
        let directory = text(&repository, "repo_path");
        let args = ["for-each-ref", "--format=%(refname:short)", "refs/heads/"];
        let listed = self.probe(&args, Path::new(&directory)).await?;
        let names = match listed.code {
            Some(0) => listed.stdout.lines().map(str::trim).collect(),
            _ => Vec::new(),
        };
        let names = names.into_iter().filter(|name| !name.is_empty());
        Ok(object([
            ("branches", JsValue::Array(names.map(js).collect())),
            ("default_branch", js(text(&repository, "default_branch"))),
        ]))
    }

    /// Records what an agent judges to be pushed. The candidate carries no authority.
    #[allow(clippy::too_many_arguments)]
    pub async fn propose_push(
        &self,
        agent: &AgentContext,
        key: Option<&str>,
        project_id: &str,
        repo_path: &str,
        branch: &str,
        local_sha: &str,
        reason: &str,
    ) -> Result<JsValue> {
        not_a_run(agent, "Un run no propone pushes.")?;
        let id = project_id.to_owned();
        let delegation = self
            .transaction(move |sql| {
                project(sql, &id)?;
                current_delegation(sql, &id)
            })
            .await?;
        let Some((_, document)) = delegation else {
            return Ok(
                check(false, "El proyecto no tiene una delegación vigente.", 409)
                    .map(|()| JsValue::Null)?,
            );
        };
        require(
            list(document.get("item_kinds"))
                .iter()
                .any(|kind| string(Some(kind)).as_deref() == Some("git_push")),
            "La delegación del proyecto no habilita pushes.",
            409,
        )?;
        let repo = real_path(repo_path);
        let snapshot = list(document.get("repositories"))
            .iter()
            .find(|entry| repo.as_deref() == Some(field(entry, "repo_path").as_str()));
        let message = "El repositorio no pertenece a la delegación vigente del proyecto.";
        require(snapshot.is_some(), message, 409)?;
        let (Some(repo), Some(snapshot)) = (repo, snapshot) else {
            return Err(ContractError::internal().into());
        };
        require(
            well_formed(branch)
                && branch != field(snapshot, "default_branch")
                && allows(list(snapshot.get("allowed_branches")), branch),
            "La rama no está permitida por la delegación o es la principal del repositorio.",
            409,
        )?;
        let tip = self.delegated().tip(branch, Path::new(&repo)).await?;
        require(
            tip.as_deref() == Some(local_sha),
            "local_sha no coincide con la punta actual de la rama local.",
            409,
        )?;
        let session = self.sessions.session(agent, key).await?;
        let session = session.map_or_else(|| agent.session_id.clone(), |found| found.id);
        let values: [String; 6] = [
            field(snapshot, "repo_id"),
            project_id.to_owned(),
            branch.to_owned(),
            local_sha.to_owned(),
            reason.to_owned(),
            agent.agent_id.clone(),
        ];
        self.transaction(move |sql| {
            let [repo, project, branch, sha, reason, agent] = values;
            let key: [Param; 3] = [
                repo.as_str().into(),
                branch.as_str().into(),
                sha.as_str().into(),
            ];
            let query = "SELECT id,state FROM push_candidates WHERE repo_id=$1 AND branch=$2 AND \
                         local_sha=$3";
            let answer = |id: JsValue, state: JsValue, repeated: bool| {
                object([
                    ("candidate_id", id),
                    ("state", state),
                    ("repeated", JsValue::Bool(repeated)),
                ])
            };
            if let Some(found) = one(sql, query, &key)? {
                let id = js(text(&found, "id"));
                return Ok(answer(id, js(text(&found, "state")), true));
            }
            sql.query(
                "UPDATE push_candidates SET state='superseded',updated_at=now() WHERE repo_id=$1 \
                 AND branch=$2 AND state='open'",
                &[repo.as_str().into(), branch.as_str().into()],
            )?;
            let id = new_id();
            sql.query(
                "INSERT INTO push_candidates(id,project_id,repo_id,branch,local_sha,reason,\
                 proposed_by_agent,proposed_by_session,state) \
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8,'open')",
                &[
                    id.as_str().into(),
                    project.into(),
                    repo.into(),
                    branch.into(),
                    sha.into(),
                    reason.into(),
                    agent.into(),
                    session.into(),
                ],
            )?;
            Ok(answer(js(id), js("open"), false))
        })
        .await
    }

    /// The commit a local branch points at.
    /// Open candidates as recorded, without reaching the remote.
    pub async fn open_push_candidates(&self, project: &str) -> Result<JsValue> {
        let id = project.to_owned();
        self.transaction(move |sql| {
            let rows = sql.query(
                "SELECT id AS candidate_id,branch,local_sha,reason FROM push_candidates WHERE \
                 project_id=$1 AND state='open' ORDER BY created_at,id",
                &[id.into()],
            )?;
            jsons(&rows)
        })
        .await
    }

    /// The close turned these candidates into items of `run`; they stop being offered.
    pub async fn mark_proposed(&self, candidates: Vec<String>, run: String) -> Result<()> {
        self.transaction(move |sql| {
            for id in &candidates {
                sql.query(
                    "UPDATE push_candidates SET state='proposed',run_id=$2,updated_at=now() WHERE \
                     id=$1 AND state='open'",
                    &[id.as_str().into(), run.as_str().into()],
                )?;
            }
            Ok(())
        })
        .await
    }
}

/// What is delegated and what of it could be pushed now; it writes nothing.
#[derive(Clone)]
pub struct Delegated {
    pub store: Store,
    pub git: Arc<dyn Git>,
}

impl Delegated {
    async fn transaction<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        sql::write(&self.store.context.db, work).await
    }

    async fn probe(&self, args: &[&str], directory: &Path) -> Result<Probe> {
        self.git.run(args, directory).await
    }

    async fn tip(&self, branch: &str, directory: &Path) -> Result<Option<String>> {
        let commit = format!("refs/heads/{branch}^{{commit}}");
        let found = self
            .probe(&["rev-parse", "--verify", "--quiet", &commit], directory)
            .await?;
        Ok((found.code == Some(0)).then(|| found.stdout.trim().to_owned()))
    }

    /// Open candidates judged against the delegation in force; an executable one carries the exact
    /// effect, the rest the reason they cannot become an item.
    pub async fn push_candidates(&self, project: &str) -> Result<Vec<JsValue>> {
        let id = project.to_owned();
        let (delegation, rows) = self
            .transaction(move |sql| {
                let delegation = current_delegation(sql, &id)?;
                let rows = sql.query(
                    "SELECT id,repo_id,branch,local_sha,reason,created_at FROM push_candidates \
                     WHERE project_id=$1 AND state='open' ORDER BY created_at,id",
                    &[id.as_str().into()],
                )?;
                Ok((delegation, rows))
            })
            .await?;
        let document = delegation.map(|(_, document)| document);
        let document = document.filter(|document| {
            list(document.get("item_kinds"))
                .iter()
                .any(|kind| string(Some(kind)).as_deref() == Some("git_push"))
        });
        let mut told = Vec::new();
        for row in rows {
            let (branch, sha) = (text(&row, "branch"), text(&row, "local_sha"));
            let mut line = Data::default();
            line.put("candidate_id".into(), js(text(&row, "id")));
            line.put("branch".into(), js(branch.as_str()));
            line.put("local_sha".into(), js(sha.as_str()));
            line.put("reason".into(), js(text(&row, "reason")));
            line.put("created_at".into(), js(text(&row, "created_at")));
            let repository = text(&row, "repo_id");
            let snapshot = document.as_ref().and_then(|document| {
                list(document.get("repositories"))
                    .iter()
                    .find(|entry| field(entry, "repo_id") == repository)
            });
            let judged = match snapshot {
                None => Err("repository_not_delegated"),
                Some(snapshot) => self.judge(snapshot, &branch, &sha).await?,
            };
            line.put("executable".into(), JsValue::Bool(judged.is_ok()));
            match judged {
                Ok(effect) => line.put("effect".into(), effect),
                Err(reason) => line.put("not_executable_reason".into(), js(reason)),
            }
            told.push(line.into_value());
        }
        Ok(told)
    }

    /// The `git_push` effect of a candidate, or why it has none.
    async fn judge(
        &self,
        snapshot: &JsValue,
        branch: &str,
        sha: &str,
    ) -> Result<std::result::Result<JsValue, &'static str>> {
        if !allows(list(snapshot.get("allowed_branches")), branch)
            || branch == field(snapshot, "default_branch")
        {
            return Ok(Err("branch_not_allowed"));
        }
        let path = field(snapshot, "repo_path");
        if self.tip(branch, Path::new(&path)).await?.as_deref() != Some(sha) {
            return Ok(Err("local_branch_moved"));
        }
        let url = field(snapshot, "canonical_remote_url");
        let reference = format!("refs/heads/{branch}");
        let remote = self
            .probe(&["ls-remote", &url, &reference], &std::env::temp_dir())
            .await?;
        if remote.code != Some(0) {
            return Ok(Err("remote_unreachable"));
        }
        let expected = remote_tip(&remote.stdout);
        if expected.as_deref() == Some(sha) {
            return Ok(Err("already_pushed"));
        }
        Ok(Ok(object([
            ("repo_id", or_null(snapshot, "repo_id")),
            ("repo_path", js(path)),
            ("canonical_remote_url", js(url)),
            ("ref", js(reference)),
            ("local_sha", js(sha)),
            ("expected_remote_sha", js(expected)),
        ])))
    }

    /// Projects whose delegation is in force, as lines of what the person follows.
    pub async fn activated_projects(&self) -> Result<Vec<AttentionLine>> {
        self.transaction(|sql| {
            let rows = sql.query(
                "SELECT a.project_id,e.title,d.created_at AS since FROM project_automation a \
                 JOIN project_delegations d ON d.project_id=a.project_id AND \
                 d.version=a.delegation_version AND d.revoked_at IS NULL JOIN entities e ON \
                 e.id=a.project_id AND e.kind='project' WHERE a.enabled=1 ORDER BY e.title,e.id",
                &[],
            )?;
            Ok(rows
                .iter()
                .map(|row| AttentionLine {
                    reference: text(row, "project_id"),
                    summary: format!("Automatización activa en {}", text(row, "title")),
                    at: text(row, "since"),
                    project_id: Some(text(row, "project_id")),
                    effect: None,
                    kind: None,
                })
                .collect())
        })
        .await
    }

    /// The pushes the daily close may offer: only those executable now.
    pub async fn pushable(&self) -> Result<Vec<AttentionLine>> {
        let mut lines = Vec::new();
        for project in self.activated_projects().await? {
            let id = project.reference.clone();
            let known = self.transaction(move |sql| repositories(sql, &id)).await?;
            for candidate in self.push_candidates(&project.reference).await? {
                let Some(effect) = candidate.get("effect") else {
                    continue;
                };
                let repository = field(effect, "repo_id");
                let path = known
                    .iter()
                    .find(|entry| field(entry, "id") == repository)
                    .map_or_else(|| field(effect, "repo_path"), |e| field(e, "repo_path"));
                let name = Path::new(&path).file_name();
                let name = name.map(|name| name.to_string_lossy().into_owned());
                let reason = field(&candidate, "reason");
                let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
                let reason = crate::data::head(&reason, 200).to_string_lossy();
                let sha = field(&candidate, "local_sha");
                let tail = match reason.is_empty() {
                    true => String::new(),
                    false => format!(": {reason}"),
                };
                lines.push(AttentionLine {
                    reference: field(&candidate, "candidate_id"),
                    summary: format!(
                        "Empujar {} de {} ({}){tail}",
                        field(&candidate, "branch"),
                        name.unwrap_or_default(),
                        sha.chars().take(7).collect::<String>(),
                    ),
                    at: field(&candidate, "created_at"),
                    project_id: project.project_id.clone(),
                    effect: Some(effect.clone()),
                    kind: Some("git_push"),
                });
            }
        }
        Ok(lines)
    }
}

impl Automation for Delegated {
    fn activated(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        Box::pin(self.activated_projects())
    }

    fn pushes(&self) -> Reply<'_, Vec<AttentionLine>, Error> {
        Box::pin(self.pushable())
    }
}

fn no_plans() -> JsValue {
    object([
        ("closed", JsValue::Array(Vec::new())),
        ("failed", JsValue::Array(Vec::new())),
    ])
}
