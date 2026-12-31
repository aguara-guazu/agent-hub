//! General policy of the assistants, their enrolment and what each project is bound to.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use hub_contracts::assistants::{PORTFOLIO_POLICY, PROFILE, WATCH};
use hub_js::JsValue;
use hub_js::path::is_absolute;
use hub_store::{Param, Row, Transaction};
use icu_normalizer::DecomposingNormalizerBorrowed;
use regress::Regex;
use serde_json::{Map, Value, json};

use super::trimmed;
use crate::data::{Data, js, to_text};
use crate::error::Result;
use crate::module::Reply;
use crate::schedules::git::Git;
use crate::sql::{one, text};
use crate::store::Store;
use crate::{Clock, Error};

const ORIGIN_TTL_MS: i64 = 300_000;
const PROJECT_REPOSITORIES: usize = 12;
const PROJECT_CHANNELS: usize = 30;

const PROJECTS: &str = "SELECT id,title,data FROM entities WHERE kind='project' AND coalesce(data->>'memory_state','')<>'archived' AND id NOT IN (SELECT project_id FROM archived_projects)";

pub(super) fn column(row: &Row, name: &str) -> Result<Value> {
    Ok(row
        .json(name)?
        .map(JsValue::to_serde)
        .unwrap_or(Value::Null))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub version: f64,
    /// A parsed general policy.
    pub config: Value,
}

pub fn read_policy(sql: &Transaction<'_>) -> Result<Policy> {
    let query = "SELECT value FROM assistant_portfolio_policy WHERE singleton=1";
    let value = match one(sql, query, &[])? {
        Some(row) => column(&row, "value")?,
        None => Value::Null,
    };
    let config = match &value["config"] {
        Value::Null => json!({}),
        config => config.clone(),
    };
    Ok(Policy {
        version: value["version"].as_f64().unwrap_or_default(),
        config: PORTFOLIO_POLICY.parse(Some(&config))?,
    })
}

/// Gives a profile with the general policy to each live project that has none.
pub fn enroll(sql: &Transaction<'_>, project: Option<&str>) -> Result<()> {
    let mut defaults = read_policy(sql)?.config;
    if let Value::Object(map) = &mut defaults {
        map.shift_remove("notifications");
        map.shift_remove("notion_contracts");
        map.insert("active".to_owned(), Value::Bool(true));
    }
    let base = PROFILE.parse(Some(&defaults))?;
    sql.query(
        "INSERT INTO assistant_profiles(project_id,config,version)
    SELECT id,$1,0 FROM entities WHERE kind='project' AND coalesce(data->>'memory_state','')<>'archived' AND id NOT IN (SELECT project_id FROM archived_projects)
    AND ($2 IS NULL OR id=$2) AND NOT EXISTS(SELECT 1 FROM assistant_profiles p WHERE p.project_id=entities.id)
    ON CONFLICT(project_id) DO NOTHING",
        &[
            Param::Json(js(base)),
            project.map_or(Param::Null, Into::into),
        ],
    )?;
    Ok(())
}

/// The accounts the connections are signed in with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlackAccount {
    pub team: String,
    pub owner: String,
}

pub trait Identities: Send + Sync {
    fn slack<'a>(&'a self, connector: &'a str) -> Reply<'a, Option<SlackAccount>, Error>;
    fn jira(&self) -> Reply<'_, Option<String>, Error>;
    fn channel_name<'a>(
        &'a self,
        _connector: &'a str,
        _channel: &'a str,
    ) -> Reply<'a, Option<String>, Error> {
        Box::pin(async { Ok(None) })
    }
    fn jira_for<'a>(
        &'a self,
        _connector: &'a str,
        _site: &'a str,
    ) -> Reply<'a, Option<String>, Error> {
        Box::pin(async { Ok(None) })
    }
}

fn pattern(source: &'static str, flags: &str) -> Option<Regex> {
    Regex::with_flags(source, flags).ok()
}

fn captured(regex: Option<Regex>, text: &str) -> Option<&str> {
    let found = regex?.find(text)?;
    text.get(found.group(1)?)
}

/// `owner/name` of a GitHub address or of the short form.
fn github(value: &str) -> Option<String> {
    let found = captured(
        pattern(
            r"^(?:(?:https?:\/\/github\.com\/|git@github\.com:|ssh:\/\/git@github\.com\/))?([\w-]+\/[\w.-]+?)\/?$",
            "i",
        ),
        trimmed(value),
    )?;
    let length = found.len();
    let slug = match length
        .checked_sub(4)
        .and_then(|at| found.split_at_checked(at))
    {
        Some((head, tail)) if tail.eq_ignore_ascii_case(".git") => head,
        _ => found,
    };
    let relative = slug.split('/').any(|part| part == "." || part == "..");
    (!slug.is_empty() && !relative).then(|| slug.to_owned())
}

/// The remote of registered folders, read with git and kept for five minutes.
pub struct Origins {
    git: Arc<dyn Git>,
    clock: Arc<dyn Clock>,
    cached: Mutex<HashMap<String, (Option<String>, i64)>>,
}

impl Origins {
    pub fn new(git: Arc<dyn Git>, clock: Arc<dyn Clock>) -> Self {
        Self {
            git,
            clock,
            cached: Mutex::default(),
        }
    }

    fn keep(&self, registered: &[String]) {
        let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        cached.retain(|folder, _| registered.contains(folder));
    }

    async fn origin(&self, folder: &str) -> Option<String> {
        let now = self.clock.now_ms();
        {
            let cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((slug, until)) = cached.get(folder)
                && *until > now
            {
                return slug.clone();
            }
        }
        let mut slug = None;
        let marker = tokio::fs::metadata(Path::new(folder).join(".git")).await;
        if marker.is_ok_and(|found| found.is_file() || found.is_dir()) {
            let args = [
                "--no-optional-locks",
                "-C",
                folder,
                "config",
                "--local",
                "--no-includes",
                "--get",
                "remote.origin.url",
            ];
            if let Ok(probe) = self.git.run(&args, Path::new(folder)).await
                && probe.code == Some(0)
            {
                slug = github(&probe.stdout);
            }
        }
        let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        cached.insert(folder.to_owned(), (slug.clone(), now + ORIGIN_TTL_MS));
        slug
    }
}

/// The channel a text names: its identifier or a link to it.
fn channel_id(value: Option<&JsValue>) -> Option<String> {
    let value = value?.as_str_units()?.to_string_lossy();
    captured(pattern(r"^([CG][A-Z0-9]{2,30})$", ""), &value)
        .or_else(|| {
            captured(
                pattern(
                    r"^https:\/\/(?:[\w-]+\.)?slack\.com\/(?:archives\/|client\/T[A-Z0-9]+\/)([CG][A-Z0-9]{2,30})(?:[/?#]|$)",
                    "",
                ),
                &value,
            )
        })
        .map(str::to_owned)
}

#[derive(Clone)]
struct Project {
    id: String,
    title: String,
    data: Data,
}

fn project(row: &Row) -> Result<Project> {
    Ok(Project {
        id: text(row, "id"),
        title: text(row, "title"),
        data: Data::new(row.json("data")?),
    })
}

/// Lowercase ASCII words joined by hyphens.
fn slug(value: &str) -> String {
    let decomposed = DecomposingNormalizerBorrowed::new_nfkd().normalize(value);
    let marks = pattern(r"\p{M}", "u");
    let mut buffer = [0; 4];
    let plain: String = decomposed
        .chars()
        .filter(|c| {
            let text = c.encode_utf8(&mut buffer);
            !marks.as_ref().is_some_and(|m| m.find(text).is_some())
        })
        .collect();
    plain
        .to_lowercase()
        .split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn data_slug(value: Option<&JsValue>) -> String {
    value
        .and_then(JsValue::as_str_units)
        .map(|units| slug(&units.to_string_lossy()))
        .unwrap_or_default()
}

fn single<'a>(mut found: impl Iterator<Item = &'a Project>) -> Option<Option<String>> {
    let first = found.next()?;
    Some(found.next().is_none().then(|| first.id.clone()))
}

/// Which project a channel belongs to: the only one assigned, the one that pins it, the one with a
/// linked source, or the one its name matches.
fn owner_of_channel(
    projects: &[Project],
    assigned: &[String],
    channel: &str,
    links: &[String],
    name: Option<&str>,
) -> Option<String> {
    let eligible = || {
        projects
            .iter()
            .filter(|p| assigned.is_empty() || assigned.contains(&p.id))
    };
    if assigned.len() == 1 {
        return eligible().next().map(|p| p.id.clone());
    }
    let pinned = eligible().filter(|p| {
        ["slack_channel_id", "slack_channel", "canal"]
            .iter()
            .any(|key| channel_id(p.data.get(key)).as_deref() == Some(channel))
    });
    if let Some(found) = single(pinned) {
        return found;
    }
    if let Some(found) = single(eligible().filter(|p| links.contains(&p.id))) {
        return found;
    }
    let mut key = slug(name.unwrap_or_default());
    for prefix in [
        "ext-",
        "cliente-",
        "client-",
        "proyecto-",
        "project-",
        "shared-",
        "connect-",
    ] {
        if let Some(rest) = key.strip_prefix(prefix) {
            key = rest.to_owned();
            break;
        }
    }
    if key.len() < 3 {
        return None;
    }
    single(eligible().filter(|p| {
        slug(&p.title) == key
            || ["cliente", "empresa"]
                .iter()
                .any(|field| data_slug(p.data.get(field)) == key)
    }))
    .flatten()
}

struct Linked {
    connector: String,
    channel: String,
    project: String,
}

fn linked_channels(sql: &Transaction<'_>) -> Result<Vec<Linked>> {
    let query = "SELECT DISTINCT s.connector_id,e.data->>'channel' AS channel,l.to_id AS project FROM sources s JOIN entities e ON e.id=s.entity_id
    JOIN links l ON l.from_id=e.id AND l.type='project' WHERE s.provider='slack' AND s.status='active' AND e.data->>'channel' IS NOT NULL";
    Ok(sql
        .query(query, &[])?
        .iter()
        .map(|row| Linked {
            connector: text(row, "connector_id"),
            channel: text(row, "channel"),
            project: text(row, "project"),
        })
        .collect())
}

fn links_of(links: &[Linked], connector: &str, channel: &str) -> Vec<String> {
    links
        .iter()
        .filter(|l| l.connector == connector && l.channel == channel)
        .map(|l| l.project.clone())
        .collect()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

struct Connector {
    id: String,
    config: Value,
    projects: Vec<String>,
}

fn connector(row: &Row) -> Result<Connector> {
    Ok(Connector {
        id: text(row, "id"),
        config: column(row, "config")?,
        projects: strings(&column(row, "project_ids")?),
    })
}

/// Whether a channel may be watched for a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Within {
    Yes,
    No,
    /// Only the name of the channel can tell.
    ByName,
}

/// `name` is the channel name, when it was already asked for.
pub fn channel_within_project(
    sql: &Transaction<'_>,
    target: &str,
    id: &str,
    channel: &str,
    name: Option<Option<&str>>,
) -> Result<Within> {
    let answer = |yes| if yes { Within::Yes } else { Within::No };
    let query =
        "SELECT config,project_ids FROM connectors WHERE id=$1 AND enabled AND provider='slack'";
    let Some(row) = one(sql, query, &[id.into()])? else {
        return Ok(Within::No);
    };
    let (config, assigned) = (
        column(&row, "config")?,
        strings(&column(&row, "project_ids")?),
    );
    if !strings(&config["channel_ids"]).iter().any(|c| c == channel) {
        return Ok(Within::No);
    }
    let projects = sql
        .query(PROJECTS, &[])?
        .iter()
        .map(project)
        .collect::<Result<Vec<_>>>()?;
    if !assigned.is_empty() {
        let listed = assigned.iter().any(|p| p == target);
        return Ok(answer(listed && projects.iter().any(|p| p.id == target)));
    }
    let links = links_of(&linked_channels(sql)?, id, channel);
    let owner = |name| owner_of_channel(&projects, &[], channel, &links, name);
    Ok(match (owner(None), name) {
        (Some(found), _) => answer(found == target),
        (None, Some(name)) => answer(owner(name).as_deref() == Some(target)),
        (None, None) => Within::ByName,
    })
}

struct Followed {
    project: Project,
    config: Value,
    overrides: Value,
    version: f64,
}

struct Registered {
    followed: Vec<Followed>,
    repositories: Vec<(String, String)>,
    slack: Vec<Connector>,
    jira: Vec<Connector>,
    links: Vec<Linked>,
}

fn registered(sql: &Transaction<'_>, connections: bool) -> Result<Registered> {
    let query = "SELECT e.id,e.title,e.data,p.config,p.source_overrides,p.version FROM assistant_profiles p INDEXED BY assistant_profiles_active_project CROSS JOIN entities e
    ON e.id=p.project_id WHERE p.config->>'active'=1 AND coalesce(e.data->>'memory_state','')<>'archived' AND e.id NOT IN (SELECT project_id FROM archived_projects) ORDER BY p.project_id";
    let followed = sql
        .query(query, &[])?
        .iter()
        .map(|row| {
            Ok(Followed {
                project: project(row)?,
                config: column(row, "config")?,
                overrides: column(row, "source_overrides")?,
                version: row.number("version").unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let repositories = sql
        .query(
            "SELECT project_id,canonical_remote_url FROM project_repositories ORDER BY project_id,id",
            &[],
        )?
        .iter()
        .map(|row| (text(row, "project_id"), text(row, "canonical_remote_url")))
        .collect();
    let connectors = |provider: &str| -> Result<Vec<Connector>> {
        if !connections {
            return Ok(Vec::new());
        }
        let query = "SELECT id,config,project_ids FROM connectors WHERE enabled AND provider=$1 ORDER BY id";
        sql.query(query, &[provider.into()])?
            .iter()
            .map(connector)
            .collect()
    };
    let slack = connectors("slack")?;
    let links = if slack.is_empty() {
        Vec::new()
    } else {
        linked_channels(sql)?
    };
    Ok(Registered {
        followed,
        repositories,
        slack,
        jira: connectors("jira")?,
        links,
    })
}

/// What a project is bound to according to the registry and the connections.
#[derive(Clone, Debug, PartialEq)]
pub struct Binding {
    pub project: String,
    pub version: f64,
    /// The parsed profile the bindings were computed from.
    pub previous: Value,
    /// `slack`, `github_repos` and `jira_owner`, to be laid over the profile.
    pub bindings: Value,
}

fn active(followed: &Followed) -> bool {
    followed.config["active"] == Value::Bool(true)
}

fn folders(project: &Project) -> Vec<String> {
    project
        .data
        .strings("folders")
        .into_iter()
        .filter(|folder| is_absolute(folder))
        .collect()
}

async fn watched(
    registered: &Registered,
    identities: &dyn Identities,
) -> HashMap<String, Vec<Value>> {
    let followed = &registered.followed;
    let manual: Vec<String> = followed
        .iter()
        .filter(|f| active(f))
        .flat_map(|f| f.overrides["slack"].as_array().into_iter().flatten())
        .map(|w| format!("{}/{}", plain(&w["team"]), plain(&w["channel"])))
        .collect();
    let mut channels: Vec<(String, Vec<(String, Value)>)> = Vec::new();
    for source in &registered.slack {
        let assigned: Vec<&Followed> = followed
            .iter()
            .filter(|f| source.projects.is_empty() || source.projects.contains(&f.project.id))
            .collect();
        if !assigned.iter().any(|f| active(f)) {
            continue;
        }
        let Ok(Some(who)) = identities.slack(&source.id).await else {
            continue;
        };
        let mut listed: Vec<String> = Vec::new();
        for channel in strings(&source.config["channel_ids"]) {
            if !listed.contains(&channel) {
                listed.push(channel);
            }
        }
        for channel in listed {
            let watch = json!({ "connector_id": source.id, "channel": channel, "owner": who.owner, "team": who.team, "colleagues": [] });
            let Ok(watch) = WATCH.parse(Some(&watch)) else {
                continue;
            };
            let key = format!("{}/{channel}", who.team);
            if manual.contains(&key) {
                continue;
            }
            let links = links_of(&registered.links, &source.id, &channel);
            let candidates: Vec<Project> = assigned.iter().map(|f| f.project.clone()).collect();
            let owner =
                |name| owner_of_channel(&candidates, &source.projects, &channel, &links, name);
            let found = match owner(None) {
                Some(found) => Some(found),
                None => {
                    let name = identities.channel_name(&source.id, &channel).await;
                    owner(name.ok().flatten().as_deref())
                }
            };
            let Some(found) = found else { continue };
            if !assigned.iter().any(|f| f.project.id == found && active(f)) {
                continue;
            }
            match channels.iter_mut().find(|(known, _)| *known == key) {
                Some((_, list)) => list.push((found, watch)),
                None => channels.push((key, vec![(found, watch)])),
            }
        }
    }
    let mut by_project: HashMap<String, Vec<Value>> = HashMap::new();
    for (_, list) in channels {
        let Some((first, watch)) = list.first().cloned() else {
            continue;
        };
        if list.iter().all(|(project, _)| *project == first) {
            by_project.entry(first).or_default().push(watch);
        }
    }
    by_project
}

fn plain(value: &Value) -> String {
    to_text(&js(value.clone()))
}

/// Jira accounts of each project, by the connections that cover it.
async fn jira_accounts(
    registered: &Registered,
    identities: &dyn Identities,
) -> HashMap<String, Vec<String>> {
    let mut accounts: HashMap<String, Vec<String>> = HashMap::new();
    for source in &registered.jira {
        let site = match &source.config["site_url"] {
            Value::Null => None,
            site => Some(plain(site)),
        };
        let asked = identities.jira_for(&source.id, site.as_deref().unwrap_or_default());
        let Ok(Some(id)) = asked.await else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let site = site.unwrap_or_else(|| "undefined".to_owned());
        let site = site.strip_suffix('/').unwrap_or(&site);
        for followed in &registered.followed {
            let project = &followed.project;
            let named = project.data.some("jira_site_url").map(to_text);
            let named = named.unwrap_or_default();
            let same_site = named.strip_suffix('/').unwrap_or(&named) == site;
            if !source.projects.contains(&project.id) && (!source.projects.is_empty() || !same_site)
            {
                continue;
            }
            let ids = accounts.entry(project.id.clone()).or_default();
            if !ids.contains(&id) {
                ids.push(id.clone());
            }
        }
    }
    accounts
}

fn unique(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for value in values {
        if !found.contains(&value) {
            found.push(value);
        }
    }
    found
}

/// The bindings of every followed project. Settings written by the person are kept.
pub async fn discover_bindings(
    store: &Store,
    identities: &dyn Identities,
    origins: &Origins,
    connections: bool,
) -> Result<Vec<Binding>> {
    let registered = store.read(move |sql| registered(sql, connections)).await?;
    let followed = &registered.followed;
    let asks = followed
        .iter()
        .any(|f| active(f) && !crate::data::truthy(Some(&js(f.overrides["jira_owner"].clone()))));
    let jira = match connections && asks {
        true => identities
            .jira()
            .await
            .ok()
            .flatten()
            .filter(|id| !id.is_empty()),
        false => None,
    };
    let accounts = match jira {
        None if connections => jira_accounts(&registered, identities).await,
        _ => HashMap::new(),
    };
    let by_project = watched(&registered, identities).await;
    let mut remotes: HashMap<String, Option<String>> = HashMap::new();
    if connections {
        let listed = unique(
            followed
                .iter()
                .filter(|f| active(f))
                .flat_map(|f| folders(&f.project)),
        );
        origins.keep(&listed);
        for folder in listed {
            let origin = origins.origin(&folder).await;
            remotes.insert(folder, origin);
        }
    }
    followed
        .iter()
        .map(|f| {
            let (project, manual) = (&f.project, &f.overrides);
            let mut urls: Vec<String> = registered
                .repositories
                .iter()
                .filter(|(id, _)| *id == project.id)
                .map(|(_, url)| url.clone())
                .collect();
            urls.extend(
                folders(project)
                    .iter()
                    .filter_map(|folder| remotes.get(folder).cloned().flatten()),
            );
            if !connections {
                urls.extend(strings(&f.config["github_repos"]));
            }
            urls.extend(
                ["repo_url", "repository", "repo"]
                    .iter()
                    .filter_map(|key| project.data.string(key)),
            );
            let mut repos = unique(
                strings(&manual["github_repos"])
                    .into_iter()
                    .chain(urls.iter().filter_map(|url| github(url))),
            );
            repos.truncate(PROJECT_REPOSITORIES);
            let mut slack: Vec<Value> = manual["slack"].as_array().cloned().unwrap_or_default();
            slack.extend(by_project.get(&project.id).cloned().unwrap_or_default());
            slack.truncate(PROJECT_CHANNELS);
            let owner = manual["jira_owner"]
                .as_str()
                .filter(|owner| !owner.is_empty())
                .map(str::to_owned)
                .or_else(|| jira.clone())
                .or_else(|| match accounts.get(&project.id).map(Vec::as_slice) {
                    Some([only]) => Some(only.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let mut bindings = Map::new();
            bindings.insert("slack".to_owned(), Value::Array(slack));
            bindings.insert("github_repos".to_owned(), json!(repos));
            bindings.insert("jira_owner".to_owned(), Value::String(owner));
            Ok(Binding {
                project: project.id.clone(),
                version: f.version,
                previous: PROFILE.parse(Some(&f.config))?,
                bindings: Value::Object(bindings),
            })
        })
        .collect()
}
