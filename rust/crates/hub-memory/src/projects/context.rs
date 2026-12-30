//! The first answer of a work session: which project its folder belongs to, what is open there and
//! what the other agents are doing.

use std::sync::LazyLock;

use hub_contracts::schema::{Schema, object, string};
use hub_contracts::timezone;
use hub_js::JsValue;
use hub_js::zone::civil;
use hub_store::Transaction;
use serde_json::{Value, json};

use crate::caller::AgentContext;
use crate::data::{Data, js, object as value};
use crate::error::Result;
use crate::module::Scope;
use crate::presence::{
    AgentProject, agent_label, is_shared, project_for_agent, project_for_path,
    shared_without_folder, touch_session,
};
use crate::projects::archive::is_archived;
use crate::projects::entities::{Entity, require_entity};
use crate::projects::{memories, notes};
use crate::sql::{json as row_json, jsons};

pub static INPUT: LazyLock<Schema> = LazyLock::new(|| {
    let path = string().trim().min(1).max(4000);
    object(vec![("path", path.optional())]).strict()
});

/// What the other modules add. Whoever is turned off adds nothing.
#[derive(Default)]
pub struct Extras {
    /// The schedules that need attention.
    pub schedules: Option<JsValue>,
    /// What can be done with audio, images and video.
    pub media: Option<JsValue>,
    /// The projects shared with other people have a forum.
    pub forum: bool,
}

/// The local time of the person at `now`, with its offset, and the offset alone.
fn local_time(now: i64) -> (String, String, String) {
    let zone = timezone::system();
    let minutes = timezone::offset_millis(&zone, now)
        .unwrap_or_default()
        .div_euclid(60_000);
    let sign = if minutes < 0 { '-' } else { '+' };
    let (hours, minutes) = (minutes.abs() / 60, minutes.abs() % 60);
    let offset = format!("{sign}{hours:02}:{minutes:02}");
    let time = timezone::zone(&zone)
        .and_then(|zone| civil(zone, now))
        .map(|at| {
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{offset}",
                at.year, at.month, at.day, at.hour, at.minute, at.second
            )
        });
    (zone, offset, time.unwrap_or_default())
}

fn assigned(
    sql: &Transaction<'_>,
    path: Option<&str>,
    agent: Option<&AgentContext>,
) -> Result<Option<AgentProject>> {
    let project = match (path, agent) {
        (Some(path), _) => match project_for_path(sql, Some(path))? {
            Some(project) => Some(AgentProject {
                shared: is_shared(sql, &project.id)?,
                id: project.id,
                title: project.title,
                folder: Some(project.folder),
            }),
            None => None,
        },
        (None, Some(agent)) => project_for_agent(sql, agent)?,
        (None, None) => None,
    };
    let Some(project) = project else {
        return Ok(None);
    };
    let archived = is_archived(sql, &project.id)?;
    Ok((!archived).then_some(project))
}

/// Where to work when no project has the folder.
fn candidates(sql: &Transaction<'_>, scope: &Scope) -> Result<JsValue> {
    let query = format!(
        "SELECT e.id,e.title,e.data->'folders' AS \"folders:json\",e.data->>'jira_project_key' AS \
         jira_project_key,EXISTS(SELECT 1 FROM shared_projects shared WHERE shared.id=e.id) AS \
         \"shared:bool\" FROM entities e WHERE e.kind='project' AND {} AND e.data->>'merged_into' \
         IS NULL ORDER BY e.updated_at DESC LIMIT 30",
        scope.project("e.id")
    );
    jsons(&sql.query(&query, &[])?)
}

fn capabilities(media: Option<JsValue>) -> JsValue {
    let mut known = Data::new(Some(&JsValue::from(&json!({
        "primary_memory": true,
        "remember": "memory_remember",
        "files": "memory_import_file",
        "retrieve_file": "memory_get_file",
        "tidy": "memory_tidy_memory",
        "formats": ["text", "images", "screenshots", "audio", "video", "PDF", "other files"],
        "max_file_mb": 25,
        "binary_search": "title, description and annotations",
    }))));
    if let Some(media) = media {
        known.assign(&media);
    }
    known.into_value()
}

fn agent_json(agent: &AgentContext) -> JsValue {
    let mut known = Data::default();
    known.set("agent_id", agent.agent_id.as_str());
    known.set("cli_kind", agent.cli_kind.as_str());
    known.set("client", agent.client.as_str());
    known.set("session_id", agent.session_id.as_str());
    known.set("cwd", agent.cwd.clone());
    if let Some(workspace) = &agent.orca_workspace_id {
        known.set("orca_workspace_id", workspace.as_str());
    }
    known.set("label", agent_label(agent));
    known.into_value()
}

fn project_json(project: &Entity, place: &AgentProject) -> JsValue {
    let place = Data::new(Some(&place.json()));
    let mut known = Data::default();
    known.set("id", project.id.as_str());
    known.set("title", project.title.as_str());
    for key in ["folder", "source", "shared"] {
        known.put(key.into(), place.get(key).cloned().unwrap_or(JsValue::Null));
    }
    for key in ["status", "description", "jira_project_key", "jira_site_url"] {
        let value = project.data.get(key).cloned();
        known.put(key.into(), value.unwrap_or(JsValue::Null));
    }
    known.into_value()
}

fn guidance(place: Option<(&Entity, &AgentProject)>, homeless: &[(String, String)]) -> String {
    let Some((project, place)) = place else {
        if homeless.is_empty() {
            return "Folder not linked to any project. If it matches one in projects, ask the \
                    person to add it there (or do it via memory_update_entity data.folders), then \
                    search with its project_id."
                .to_owned();
        }
        let named = homeless
            .iter()
            .map(|(id, title)| format!("«{title}» ({id})"));
        return format!(
            "Hay proyectos compartidos sin carpeta local: {}. Asocia esta carpeta a uno de ellos; \
             no crees un proyecto nuevo para reemplazarlo.",
            named.collect::<Vec<_>>().join(", ")
        );
    };
    let shared = if place.shared { "compartido " } else { "" };
    let source = match place.folder {
        Some(_) => "su carpeta local",
        None => "su canal o equipo",
    };
    format!(
        "La sesión trabaja en el proyecto {shared}«{}» ({}) por {source}. Usa ese project_id y no \
         crees otro proyecto para este trabajo.",
        project.title, project.id
    )
}

/// `extras` receives the project of the session.
pub fn context(
    sql: &Transaction<'_>,
    input: &Value,
    agent: Option<&AgentContext>,
    scope: &Scope,
    now: i64,
    extras: impl FnOnce(&Transaction<'_>, Option<&str>) -> Result<Extras>,
) -> Result<JsValue> {
    if let Some(agent) = agent {
        touch_session(sql, agent)?;
    }
    let asked = input["path"].as_str();
    let place = assigned(sql, asked, agent)?;
    notes::sweep(sql)?;
    let own = place.as_ref().map(|place| place.id.as_str());
    let project = match own {
        Some(id) => Some(require_entity(sql, id, Some("project"))?),
        None => None,
    };
    let owner = [own.into()];
    let tasks = sql.query(
        "SELECT id,kind,title,status,external_key,external_status,assignee,updated_at FROM tasks \
         WHERE project_id=$1 AND status IN ('todo','in_progress','blocked') ORDER BY CASE status \
         WHEN 'in_progress' THEN 0 WHEN 'blocked' THEN 1 ELSE 2 END,updated_at DESC LIMIT 15",
        &owner,
    )?;
    let working = sql.query(
        "SELECT id,agent_label,cli_kind,text,task_id,updated_at,session_id FROM agent_notes WHERE \
         state='working' AND project_id IS $1 ORDER BY updated_at DESC LIMIT 20",
        &owner,
    )?;
    let recent = sql.query(
        "SELECT id,agent_label,text,state,finish_reason,updated_at FROM agent_notes WHERE \
         state<>'working' AND project_id IS $1 ORDER BY updated_at DESC LIMIT 10",
        &owner,
    )?;
    let (projects, homeless) = match own {
        Some(_) => (JsValue::Array(Vec::new()), Vec::new()),
        None => (candidates(sql, scope)?, shared_without_folder(sql, scope)?),
    };
    let remembered = sql.query(
        "SELECT id,title,substr(data->>'text',1,1200) AS text,data->>'memory_category' AS \
         category,data->>'memory_confidence' AS confidence,data->>'memory_expires_at' AS \
         expires_at,data->>'memory_pinned' AS pinned,updated_at FROM entities WHERE \
         data->>'agent_memory' IN (1,'true') AND COALESCE(data->>'memory_state','active')='active' \
         AND (data->>'memory_project_id' IS NULL OR data->>'memory_project_id' IS $1) ORDER BY \
         (data->>'memory_pinned') IN (1,'true') DESC,CAST(data->>'memory_importance' AS INTEGER) \
         DESC,updated_at DESC LIMIT 8",
        &owner,
    )?;
    let maintenance = memories::maintenance(sql, own, now)?;
    let extras = extras(sql, own)?;

    let mut answer = Data::default();
    if let Some(schedules) = extras.schedules {
        answer.put("scheduler".into(), schedules);
    }
    let mut put = |key: &str, value: JsValue| answer.put(key.into(), value);
    put("memories", jsons(&remembered)?);
    put("maintenance", maintenance);
    put("memory_capabilities", capabilities(extras.media));
    put("agent", agent.map_or(JsValue::Null, agent_json));
    let folder = agent.and_then(|agent| agent.cwd.as_deref());
    put("path", js(asked.or(folder)));
    let (zone, offset, time) = local_time(now);
    put(
        "person_time",
        value([
            ("timezone", js(zone)),
            ("utc_offset", js(offset)),
            ("now_local", js(time)),
        ]),
    );
    let place = project.as_ref().zip(place.as_ref());
    put(
        "project",
        place.map_or(JsValue::Null, |(project, place)| {
            project_json(project, place)
        }),
    );
    put("open_tasks", jsons(&tasks)?);
    let session = agent.map(|agent| agent.session_id.as_str());
    let (own_notes, others): (Vec<_>, Vec<_>) = working
        .iter()
        .partition(|note| session.is_some() && note.text("session_id") == session);
    let of = |notes: Vec<_>| -> Result<JsValue> {
        let notes = notes.into_iter().map(row_json);
        Ok(JsValue::Array(notes.collect::<Result<_>>()?))
    };
    put("working_notes", of(others)?);
    put("own_working_notes", of(own_notes)?);
    put("recent_notes", jsons(&recent)?);
    put("projects", projects);
    if !homeless.is_empty() {
        let project = |(id, title): &(String, String)| {
            value([("id", js(id.as_str())), ("title", js(title.as_str()))])
        };
        let known = homeless.iter().map(project).collect();
        put("shared_without_folder", JsValue::Array(known));
    }
    put("guidance", js(guidance(place, &homeless)));
    if let Some(id) = own
        && extras.forum
        && is_shared(sql, id)?
    {
        put(
            "collaboration",
            value([
                ("shared", js(true)),
                ("project_id", js(id)),
                ("skill", js("hub-collaboration")),
            ]),
        );
    }
    Ok(answer.into_value())
}
