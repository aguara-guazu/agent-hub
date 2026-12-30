//! The folder where a session works, and the project it belongs to.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_js::path::{realpath_promises, resolve};
use hub_store::Transaction;
use tokio::process::Command;
use tokio::time::timeout;

use crate::caller::AgentContext;
use crate::data::Data;
use crate::error::Result;
use crate::presence::project_for_path;
use crate::sql::{one, text};
use crate::store::Store;

const GIT_LIMIT: Duration = Duration::from_secs(5);
const GIT_OUTPUT: usize = 8192;

pub(super) fn real(path: &str) -> Option<PathBuf> {
    let path = resolve(Path::new(path)).ok()?;
    realpath_promises(&path).ok()
}

pub(super) fn shown(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Whether `path` is `folder` or is inside it: `/repo2` is not inside `/repo`.
fn within(path: &Path, folder: &Path) -> bool {
    if !cfg!(windows) {
        return path.starts_with(folder);
    }
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    lower(path).starts_with(lower(folder))
}

/// The folder and the repository of a working tree of Git.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkTree {
    pub root: PathBuf,
    pub branch: Option<String>,
    pub repository: PathBuf,
}

enum Git {
    /// It could not be asked.
    Absent,
    Refused,
}

async fn git(folder: &Path, arguments: &[&str]) -> Result<String, Git> {
    let mut command = Command::new("git");
    command.arg("-C").arg(folder).args(arguments);
    // What the hub inherited must not lead to the working tree of another session.
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"] {
        command.env_remove(name);
    }
    command.stdin(Stdio::null()).kill_on_drop(true);
    let asked: io::Result<Output> = match timeout(GIT_LIMIT, command.output()).await {
        Ok(asked) => asked,
        Err(_) => return Err(Git::Absent),
    };
    let output = asked.map_err(|_| Git::Absent)?;
    if !output.status.success() || output.stdout.len() > GIT_OUTPUT {
        return Err(Git::Refused);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

impl WorkTree {
    pub async fn of(path: &str) -> Result<Self, ContractError> {
        Self::find(path).await.map_err(|failure| match failure {
            Git::Absent => ContractError::new(
                503,
                "No se pudo ejecutar Git para verificar el worktree. Reintentá cuando Git esté \
                 disponible.",
            ),
            Git::Refused => ContractError::new(
                409,
                "La colaboración requiere un worktree Git disponible. Abrí la sesión dentro de un \
                 worktree; para tareas paralelas usá worktrees distintos.",
            ),
        })
    }

    async fn find(path: &str) -> Result<Self, Git> {
        let folder = real(path).ok_or(Git::Refused)?;
        if git(&folder, &["rev-parse", "--is-inside-work-tree"]).await? != "true" {
            return Err(Git::Refused);
        }
        let root = git(&folder, &["rev-parse", "--show-toplevel"]).await?;
        let root = real(&root).ok_or(Git::Refused)?;
        let branch = git(&root, &["symbolic-ref", "--short", "HEAD"]).await;
        let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let common = real(&git(&root, &common).await?).ok_or(Git::Refused)?;
        Ok(Self {
            repository: common.parent().unwrap_or(&common).to_owned(),
            branch: branch.ok(),
            root,
        })
    }
}

/// The declared folders of every project, as the disk has them.
#[derive(Clone, Debug, Default)]
pub(super) struct Declared(Vec<(String, PathBuf)>);

/// A project and the folders it declares.
type Folders = Vec<(String, Vec<String>)>;

fn declared(sql: &Transaction<'_>) -> Result<Folders> {
    let query = "SELECT id,data FROM entities WHERE kind='project' AND data->>'merged_into' IS \
                 NULL AND json_type(data,'$.folders')='array'";
    let mut found = Vec::new();
    for project in &sql.query(query, &[])? {
        let folders = Data::new(project.json("data")?).strings("folders");
        found.push((text(project, "id"), folders));
    }
    Ok(found)
}

impl Declared {
    /// To be called on a thread that may block.
    fn on_disk(folders: Folders) -> Self {
        let mut found = Vec::new();
        for (project, folders) in folders {
            for folder in folders {
                let resolved = || resolve(Path::new(&folder)).unwrap_or_else(|_| (&folder).into());
                found.push((project.clone(), real(&folder).unwrap_or_else(resolved)));
            }
        }
        Self(found)
    }

    /// The project with the longest folder that holds one of the paths.
    fn holding(&self, paths: &[&str]) -> Option<&str> {
        let mut best: Option<(&str, usize)> = None;
        for (project, folder) in &self.0 {
            let length = hub_js::utf16_len(&folder.to_string_lossy());
            let holds = paths.iter().any(|path| within(Path::new(path), folder));
            if holds && best.is_none_or(|(_, longest)| length > longest) {
                best = Some((project, length));
            }
        }
        best.map(|(project, _)| project)
    }

    pub fn project(&self, sql: &Transaction<'_>, paths: &[&str]) -> Result<Option<String>> {
        for path in paths {
            if let Some(exact) = project_for_path(sql, Some(path))? {
                return Ok(Some(exact.id));
            }
        }
        Ok(self.holding(paths).map(str::to_owned))
    }

    pub async fn of(store: &Store) -> Result<Self> {
        let folders = store.read(declared).await?;
        blocking(move || Ok(Self::on_disk(folders))).await
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        Err(_) => Err(hub_store::Error::rejected("worker_lost").into()),
    }
}

/// Where a session that was never seen works.
#[derive(Clone, Debug)]
pub struct Place {
    pub path: String,
    pub name: String,
    pub branch: Option<String>,
    pub repository: Option<String>,
    pub workspace: Option<String>,
    pub project: Option<String>,
}

impl Place {
    pub async fn of(store: &Store, agent: &AgentContext, asked: Option<&str>) -> Result<Self> {
        let folder = Self::folder(agent, asked).await?;
        let workspace = Self::workspace(store, agent, &folder).await?;
        let tree = WorkTree::of(&folder).await.ok();
        let path = tree.as_ref().map_or(folder, |tree| shown(&tree.root));
        let repository = tree.as_ref().map(|tree| shown(&tree.repository));
        let known = Declared::of(store).await?;
        let paths = (path.clone(), repository.clone());
        let project = store
            .read(move |sql| {
                let (path, repository) = &paths;
                known.project(sql, &[path, repository.as_ref().unwrap_or(path)])
            })
            .await?;
        let name = Path::new(&path).file_name();
        Ok(Self {
            name: name.map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned()),
            branch: tree.and_then(|tree| tree.branch),
            path,
            repository,
            workspace,
            project,
        })
    }

    /// The folder of the session gives its project: a path it asks for can only be inside.
    async fn folder(agent: &AgentContext, asked: Option<&str>) -> Result<String> {
        let asked = asked.filter(|path| !path.is_empty()).map(str::to_owned);
        let own = agent.cwd.clone().filter(|own| !own.is_empty());
        blocking(move || {
            let path = match (asked, own) {
                (Some(asked), Some(own)) => {
                    let base = real(&own).or_else(|| resolve(Path::new(&own)).ok());
                    let inside = real(&asked)
                        .zip(base)
                        .is_some_and(|(path, base)| within(&path, &base));
                    if inside { asked } else { own }
                }
                (asked, own) => {
                    let missing = "La sesión necesita una carpeta de trabajo";
                    let path = asked.or(own);
                    path.ok_or_else(|| ContractError::new(409, missing))?
                }
            };
            let folder = real(&path).filter(|folder| folder.is_dir());
            let missing = "La carpeta de trabajo no está disponible.";
            let folder = folder.ok_or_else(|| ContractError::new(409, missing))?;
            Ok(shown(&folder))
        })
        .await
    }

    /// The space of Orca that the session says it is in, unless its folder is somewhere else.
    async fn workspace(
        store: &Store,
        agent: &AgentContext,
        folder: &str,
    ) -> Result<Option<String>> {
        let Some(asked) = agent.orca_workspace_id.as_ref().filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        let (workspace, id) = (asked.clone(), asked.clone());
        let known = store
            .read(move |sql| {
                let query = "SELECT path FROM chat_channels WHERE orca_workspace_id=$1 ORDER BY \
                             created_at LIMIT 1";
                Ok(one(sql, query, &[id.into()])?.map(|row| text(&row, "path")))
            })
            .await?;
        let own = folder.to_owned();
        blocking(move || {
            let named = workspace.split_once("::").map(|(_, path)| path.to_owned());
            let claimed = named.or(known).unwrap_or_else(|| own.clone());
            let holds = real(&claimed).is_some_and(|claimed| within(Path::new(&own), &claimed));
            Ok(holds.then_some(workspace))
        })
        .await
    }
}
