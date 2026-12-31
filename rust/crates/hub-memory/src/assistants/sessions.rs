//! The conversations of the assistants with the terminal clients: the folder each turn works in,
//! the session it continues and what it is given.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use hub_contracts::ContractError;
use hub_fleet::login::{Login, Source};
use hub_js::path::is_absolute;
use hub_store::Param;

use super::terminal::{Terminal, TerminalAnswer, TerminalInput};
use super::verify::real_path;
use crate::cancel::Cancel;
use crate::data::{string, truthy};
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::sql::{texts, write};
use crate::store::Store;

const SESSION_MISSING: &str = "assistant_session_missing";
const LOGIN_REQUIRED: &str = "login_required";

/// What a turn is given to form teams. Dropping the grant ends it.
pub struct TeamTurn {
    pub env: Vec<(String, String)>,
    pub guidance: String,
    pub grant: Box<dyn Send + Sync>,
}

pub trait OpenTeams: Send + Sync {
    /// `None` when the project may not form teams.
    fn open<'a>(
        &'a self,
        project: &'a str,
        cwd: &'a Path,
        cancel: &'a Cancel,
    ) -> Reply<'a, Option<TeamTurn>, Error>;
}

/// The Hub tools of a provider that only read.
pub trait ReadTools: Send + Sync {
    fn of(&self, provider: &str) -> Vec<String>;
}

/// The evidence about the login of Claude Code that each turn gives.
pub trait ClaudeSession: Send + Sync {
    fn required(&self);
    fn working(&self) -> Reply<'_, (), Error>;
}

impl ClaudeSession for Login {
    fn required(&self) {
        self.required_by_assistant();
    }

    fn working(&self) -> Reply<'_, (), Error> {
        Box::pin(async {
            self.works(Source::Assistant).await;
            Ok(())
        })
    }
}

#[derive(Clone, Default)]
pub struct Ports {
    pub teams: Option<Arc<dyn OpenTeams>>,
    pub read_tools: Option<Arc<dyn ReadTools>>,
    pub claude: Option<Arc<dyn ClaudeSession>>,
}

/// Where a turn happens and which conversation it belongs to.
#[derive(Clone, Copy, Debug)]
pub struct Place<'a> {
    pub project: &'a str,
    /// The repository the profile names.
    pub repository: &'a str,
    /// Turns of one conversation run one after the other and continue the same session.
    pub conversation: Option<&'a str>,
    /// Without it the turn is shared by projects, and forms no teams.
    pub team: bool,
    /// The worktree of a development task.
    pub worktree: Option<&'a Path>,
}

type Lane = Arc<tokio::sync::Mutex<()>>;

pub struct AssistantSessions {
    store: Store,
    terminal: Arc<dyn Terminal>,
    ports: Ports,
    lanes: Mutex<HashMap<(String, String), Lane>>,
}

fn aborted() -> Error {
    ContractError::new(500, "This operation was aborted").into()
}

fn live(cancel: &Cancel) -> Result<()> {
    match cancel.is_cancelled() {
        true => Err(aborted()),
        false => Ok(()),
    }
}

fn coded(error: &Error, code: &str) -> bool {
    matches!(error, Error::Refused(refusal) if refusal.code.as_deref() == Some(code))
}

impl AssistantSessions {
    pub fn new(store: Store, terminal: Arc<dyn Terminal>, ports: Ports) -> Self {
        Self {
            store,
            terminal,
            ports,
            lanes: Mutex::default(),
        }
    }

    /// Runs `input` in the folder and the session of `place`. Its `cwd`, `session` and
    /// `read_tools` are set here, and its `env` and `prompt` are completed.
    pub async fn run(
        &self,
        place: Place<'_>,
        input: TerminalInput,
        cancel: &Cancel,
    ) -> Result<TerminalAnswer> {
        let Some(conversation) = place.conversation else {
            return self.turn(place, input, cancel).await;
        };
        let key = (place.project.to_owned(), conversation.to_owned());
        let lane = {
            let mut lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
            lanes.entry(key.clone()).or_default().clone()
        };
        let done = {
            let _turn = lane.lock().await;
            self.turn(place, input, cancel).await
        };
        let mut lanes = self.lanes.lock().unwrap_or_else(PoisonError::into_inner);
        if Arc::strong_count(&lane) == 2 {
            lanes.remove(&key);
        }
        done
    }

    async fn turn(
        &self,
        place: Place<'_>,
        mut input: TerminalInput,
        cancel: &Cancel,
    ) -> Result<TerminalAnswer> {
        live(cancel)?;
        input.cwd = match place.worktree {
            Some(worktree) => worktree.to_owned(),
            None => self.workspace(&place).await?,
        };
        let previous = self.previous(&place, &input).await?;
        let teams = match &self.ports.teams {
            Some(teams) if place.team => teams.open(place.project, &input.cwd, cancel).await?,
            _ => None,
        };
        if let Some(teams) = &teams {
            input.env.extend(teams.env.iter().cloned());
            input.prompt = format!("{}\n\n{}", teams.guidance, input.prompt);
        }
        if input.provider == "kiro"
            && let Some(key) = self.kiro_key()?
        {
            input.env.push(("KIRO_API_KEY".to_owned(), key));
        }
        if let Some(tools) = &self.ports.read_tools {
            input.read_tools = tools.of(&input.provider);
        }
        input.session = previous.clone();
        let mut answer = self.request(input.clone(), cancel).await;
        // A rejected resume did not start a turn. The transcript in the prompt seeds its replacement.
        if previous.is_some() && answer.as_ref().is_err_and(|e| coded(e, SESSION_MISSING)) {
            live(cancel)?;
            input.session = None;
            answer = self.request(input.clone(), cancel).await;
        }
        let answer = answer?;
        live(cancel)?;
        if let (Some(conversation), Some(session)) = (place.conversation, &answer.session) {
            self.keep(place.project, conversation, &input, session)
                .await?;
        }
        Ok(answer)
    }

    async fn request(&self, input: TerminalInput, cancel: &Cancel) -> Result<TerminalAnswer> {
        let claude = self
            .ports
            .claude
            .as_ref()
            .filter(|_| input.provider == "claude_code");
        let answer = self.terminal.run(input, cancel).await;
        match (&answer, claude) {
            (Ok(_), Some(claude)) => claude.working().await?,
            (Err(error), _) if coded(error, LOGIN_REQUIRED) => {
                if let Some(claude) = &self.ports.claude {
                    claude.required();
                }
            }
            _ => {}
        }
        answer
    }

    fn kiro_key(&self) -> Result<Option<String>> {
        let secret = self.store.context.vault.read("kiro")?;
        let key = secret.and_then(|secret| {
            let key = secret.expose().get("api_key");
            key.filter(|key| truthy(Some(key)))
                .and_then(|key| string(Some(key)))
        });
        Ok(key)
    }

    async fn workspace(&self, place: &Place<'_>) -> Result<PathBuf> {
        if place.team {
            let (project, repository) = (place.project.to_owned(), place.repository.to_owned());
            let mut paths = self
                .store
                .read(move |sql| {
                    let query = "SELECT repo_path AS path FROM project_repositories WHERE project_id=$1
       UNION SELECT f.value AS path FROM entities e,json_each(e.data,'$.folders') f WHERE e.id=$1 AND f.type='text'
       ORDER BY path";
                    let rows = sql.query(query, &[project.as_str().into()])?;
                    Ok(texts(&rows, "path"))
                })
                .await?;
            if let Some(at) = paths.iter().position(|path| *path == repository) {
                let configured = paths.remove(at);
                paths.insert(0, configured);
            }
            for path in paths {
                if is_absolute(&path) && Path::new(&path).is_dir() {
                    return Ok(real_path(Path::new(&path))?);
                }
            }
        }
        let name = match place.team {
            true => place.project,
            false => "portfolio",
        };
        let directory = &self.store.context.directory;
        let folder = directory.join("assistant-workspaces").join(name);
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&folder)?;
        Ok(real_path(&folder)?)
    }

    async fn previous(&self, place: &Place<'_>, input: &TerminalInput) -> Result<Option<String>> {
        let Some(conversation) = place.conversation else {
            return Ok(None);
        };
        let params = identity(place.project, conversation, input);
        self.store
            .read(move |sql| {
                let query = "SELECT native_id FROM assistant_terminal_sessions WHERE project_id=$1 AND conversation=$2 AND provider=$3 AND model=$4 AND effort=$5 AND cwd=$6";
                let rows = sql.query(query, &params)?;
                let found = texts(&rows, "native_id").into_iter().next();
                Ok(found.filter(|session| !session.is_empty()))
            })
            .await
    }

    async fn keep(
        &self,
        project: &str,
        conversation: &str,
        input: &TerminalInput,
        session: &str,
    ) -> Result<()> {
        if session.is_empty() {
            return Ok(());
        }
        let mut params = identity(project, conversation, input).to_vec();
        params.push(session.into());
        write(&self.store.context.db, move |sql| {
                let query = "INSERT INTO assistant_terminal_sessions(project_id,conversation,provider,model,effort,cwd,native_id) VALUES($1,$2,$3,$4,$5,$6,$7)
           ON CONFLICT(project_id,conversation) DO UPDATE SET provider=excluded.provider,model=excluded.model,effort=excluded.effort,cwd=excluded.cwd,native_id=excluded.native_id";
                sql.query(query, &params)?;
                Ok(())
            })
            .await
    }
}

/// The columns that say which session a turn continues.
fn identity(project: &str, conversation: &str, input: &TerminalInput) -> [Param; 6] {
    [
        project.into(),
        conversation.into(),
        input.provider.as_str().into(),
        input.model.as_str().into(),
        input.effort.as_str().into(),
        input.cwd.to_string_lossy().as_ref().into(),
    ]
}
