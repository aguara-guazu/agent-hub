//! Where the session of an agent works.

use hub_js::{JsValue, lower, utf16_len};
use hub_store::Transaction;

use crate::caller::AgentContext;
use crate::data::Data;
use crate::error::Result;
use crate::module::Scope;
use crate::sql::{exists, flag, one, text};

/// States in which a team plan still gives its members a place.
pub(crate) const ACTIVE_PLANS: &str = "'launching','launched','partial','uncertain','active'";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentProject {
    pub id: String,
    pub title: String,
    /// Declared folder that holds the one of the session; `None` when its channel gave the project.
    pub folder: Option<String>,
    pub shared: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathProject {
    pub id: String,
    pub title: String,
    pub folder: String,
}

pub(crate) fn same_path(a: &str, b: &str) -> bool {
    match cfg!(target_os = "linux") {
        true => a == b,
        false => lower(a) == lower(b),
    }
}

pub fn normalize_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    match path.trim_end_matches('/') {
        "" => "/".to_owned(),
        path => path.to_owned(),
    }
}

fn holds(folder: &str, path: &str) -> bool {
    let units: Vec<u16> = path.encode_utf16().take(utf16_len(folder) + 1).collect();
    let start = String::from_utf16_lossy(&units);
    same_path(path, folder) || same_path(&start, &format!("{folder}/"))
}

/// The project whose declared folder is the longest prefix of `path`.
pub fn project_for_path(sql: &Transaction<'_>, path: Option<&str>) -> Result<Option<PathProject>> {
    let Some(path) = path.filter(|path| !path.is_empty()) else {
        return Ok(None);
    };
    let path = normalize_path(path);
    let projects = sql.query(
        "SELECT id,title,data FROM entities WHERE kind='project' AND data->>'merged_into' IS NULL \
         AND json_type(data,'$.folders')='array' AND json_array_length(data,'$.folders')>0",
        &[],
    )?;
    let mut best: Option<PathProject> = None;
    for project in &projects {
        for folder in Data::new(project.json("data")?).strings("folders") {
            let folder = normalize_path(&folder);
            let longer = |best: &PathProject| utf16_len(&folder) > utf16_len(&best.folder);
            if holds(&folder, &path) && best.as_ref().is_none_or(longer) {
                best = Some(PathProject {
                    id: text(project, "id"),
                    title: text(project, "title"),
                    folder,
                });
            }
        }
    }
    Ok(best)
}

pub fn is_shared(sql: &Transaction<'_>, project: &str) -> Result<bool> {
    let query = "SELECT 1 FROM shared_projects WHERE id=$1";
    exists(sql, query, &[project.into()])
}

/// Project of the channel of a chat session, or of the team it joined.
pub fn session_project(sql: &Transaction<'_>, session: &str) -> Result<Option<String>> {
    let query = format!(
        "SELECT COALESCE((SELECT master.project_id FROM chat_team_members m JOIN chat_team_plans p \
         ON p.id=m.team_id JOIN chat_channels master ON master.id=p.master_channel_id WHERE \
         m.session_id=s.id AND m.channel_id=s.channel_id AND m.state='joined' AND p.state IN \
         ({ACTIVE_PLANS}) ORDER BY p.created_at DESC LIMIT 1),c.project_id) AS project_id FROM \
         chat_sessions s JOIN chat_channels c ON c.id=s.channel_id WHERE s.id=$1"
    );
    let row = one(sql, &query, &[session.into()])?;
    Ok(row.and_then(|row| row.text("project_id").map(str::to_owned)))
}

/// The project of the folder of the session, or else the one of its channel.
pub fn project_for_agent(
    sql: &Transaction<'_>,
    agent: &AgentContext,
) -> Result<Option<AgentProject>> {
    if let Some(project) = project_for_path(sql, agent.cwd.as_deref())? {
        return Ok(Some(AgentProject {
            shared: is_shared(sql, &project.id)?,
            id: project.id,
            title: project.title,
            folder: Some(project.folder),
        }));
    }
    let session = one(
        sql,
        "SELECT id FROM chat_sessions WHERE agent_id=$1 AND gateway_session_id=$2 AND removed_at \
         IS NULL AND closed_at IS NULL ORDER BY event_at DESC LIMIT 1",
        &[
            agent.agent_id.as_str().into(),
            agent.session_id.as_str().into(),
        ],
    )?;
    let Some(session) = session else {
        return Ok(None);
    };
    let Some(project) = session_project(sql, &text(&session, "id"))? else {
        return Ok(None);
    };
    let row = one(
        sql,
        "SELECT id,title,EXISTS(SELECT 1 FROM shared_projects shared WHERE shared.id=entities.id) \
         AS \"shared:bool\" FROM entities WHERE id=$1 AND kind='project' AND data->>'merged_into' \
         IS NULL",
        &[project.into()],
    )?;
    Ok(row.map(|row| AgentProject {
        id: text(&row, "id"),
        title: text(&row, "title"),
        folder: None,
        shared: flag(&row, "shared"),
    }))
}

/// Id and title of every shared project that no folder of this computer belongs to.
pub fn shared_without_folder(
    sql: &Transaction<'_>,
    scope: &Scope,
) -> Result<Vec<(String, String)>> {
    let query = format!(
        "SELECT e.id,e.title FROM shared_projects shared JOIN entities e ON e.id=shared.id WHERE \
         {} AND e.data->>'merged_into' IS NULL AND \
         COALESCE(json_array_length(e.data,'$.folders'),0)=0 ORDER BY e.updated_at DESC,e.id",
        scope.project("e.id")
    );
    let rows = sql.query(&query, &[])?;
    let project = |row| (text(row, "id"), text(row, "title"));
    Ok(rows.iter().map(project).collect())
}

/// Name of a session in what people read.
pub fn agent_label(agent: &AgentContext) -> String {
    let name = match agent.cli_kind.as_str() {
        "claude_code" => "Claude Code",
        "codex_cli" => "Codex",
        "gemini_cli" => "Gemini CLI",
        "antigravity" => "Antigravity",
        "kiro" => "Kiro",
        "claude_desktop" => "Claude Desktop",
        "opencode" => "OpenCode",
        kind => [agent.client.as_str(), kind]
            .into_iter()
            .find(|name| !name.is_empty())
            .unwrap_or("Agente"),
    };
    let session = agent.session_id.strip_prefix("native:");
    let session = session.unwrap_or(&agent.session_id);
    let session = crate::data::head(session, 6).to_string_lossy();
    format!("{name} · {session}")
}

/// Records that the session is alive and returns its project. The folder of a project may change
/// while the session goes on, so it is looked up every time.
pub fn touch_session(sql: &Transaction<'_>, agent: &AgentContext) -> Result<Option<String>> {
    let project = project_for_agent(sql, agent)?.map(|project| project.id);
    sql.query(
        "INSERT INTO agent_sessions(id,agent_id,agent_label,cli_kind,cwd,project_id) \
         VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(id) DO UPDATE SET last_seen_at=now(),ended_at=NULL,\
         cwd=excluded.cwd,project_id=excluded.project_id,agent_label=excluded.agent_label",
        &[
            agent.session_id.as_str().into(),
            agent.agent_id.as_str().into(),
            agent_label(agent).into(),
            agent.cli_kind.as_str().into(),
            agent.cwd.clone().into(),
            project.clone().into(),
        ],
    )?;
    Ok(project)
}

impl AgentProject {
    pub fn json(&self) -> JsValue {
        use crate::data::{js, object};
        let source = if self.folder.is_some() {
            "folder"
        } else {
            "channel"
        };
        object([
            ("id", js(self.id.as_str())),
            ("title", js(self.title.as_str())),
            ("folder", js(self.folder.clone())),
            ("source", js(source)),
            ("shared", js(self.shared)),
        ])
    }
}
