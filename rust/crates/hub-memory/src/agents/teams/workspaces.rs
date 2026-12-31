//! Where the members of a team work: a working tree of Git for each one, or an empty folder when
//! the one of the team has no repository.

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_contracts::ContractError;
use hub_contracts::core::sha256;
use hub_contracts::error::check;
use hub_js::path::{is_absolute, realpath_promises};
use hub_js::utf16_len;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::folders::{real, shown};
#[cfg(unix)]
use super::commands::LIMIT;
use super::commands::{Commands, Mute};
use crate::data::new_id;

pub const VIRTUAL: &str = "virtual";
const WORK_TREES: &str = "fleet-worktrees";
const FOLDERS: &str = "fleet-workspaces";
const MANIFESTS: &str = "virtual-workspaces";
const LOOK: Duration = Duration::from_secs(5);
/// The files of a large repository take longer than a question.
const CHECKOUT: Duration = Duration::from_secs(120);

type Result<T> = std::result::Result<T, ContractError>;

/// The fields and their order are those of the plans that are already written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub path: String,
    pub repo_id: String,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

impl Workspace {
    pub fn is_virtual(&self) -> bool {
        self.kind.as_deref() == Some(VIRTUAL)
    }

    pub fn is_same_place(&self, other: &Self) -> bool {
        self.id == other.id && self.path == other.path && self.repo_id == other.repo_id
    }
}

/// Written beside a working tree that the hub made, so that only those are taken away.
#[derive(Debug, Serialize, Deserialize)]
struct Owner {
    /// `false` when its dependencies are not a copy.
    template: Value,
    id: String,
    source: String,
    repo: String,
    dev: String,
    ino: String,
}

#[derive(Clone, Debug)]
pub struct Workspaces {
    pub directory: PathBuf,
    pub commands: Commands,
}

fn refused(status: u16, message: &str) -> ContractError {
    ContractError::new(status, message)
}

fn broken(_: impl std::error::Error) -> ContractError {
    ContractError::internal()
}

fn encode(path: &str) -> String {
    URL_SAFE_NO_PAD.encode(path)
}

/// Only what `encode` gives.
fn decode(token: &str) -> Option<String> {
    let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
    let path = String::from_utf8(bytes).ok()?;
    (encode(&path) == token).then_some(path)
}

pub(super) fn is_safe(id: &str) -> bool {
    let control = |letter: char| letter < ' ' || letter == '\x7f';
    !id.is_empty() && utf16_len(id) <= 4000 && !id.contains(control)
}

fn is_revision(head: &str) -> bool {
    (40..=64).contains(&head.len()) && head.bytes().all(|letter| letter.is_ascii_hexdigit())
}

fn is_name(name: &str) -> bool {
    let plain = |letter: u8| letter.is_ascii_lowercase() || letter.is_ascii_digit();
    let first = name.bytes().next();
    name.len() <= 80
        && first.is_some_and(plain)
        && name.bytes().all(|letter| plain(letter) || letter == b'-')
}

/// A new file that only its owner reads, on the disk when this returns.
fn keep(path: &Path, text: &str) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(unix)]
fn identity(path: &Path) -> io::Result<(String, String)> {
    use std::os::unix::fs::MetadataExt;
    let info = fs::symlink_metadata(path)?;
    match info.is_dir() {
        true => Ok((info.dev().to_string(), info.ino().to_string())),
        false => Err(ErrorKind::NotADirectory.into()),
    }
}

/// Nothing takes a working tree away on Windows.
#[cfg(windows)]
fn identity(_: &Path) -> io::Result<(String, String)> {
    Ok(("0".into(), "0".into()))
}

/// Asks, as many times as it is needed, whether something may still be done.
pub type Ask<'a> = &'a (dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync);

impl Workspaces {
    /// A folder that is in no repository. Everything else that Git refuses is a fault to repair,
    /// not a folder without Git.
    async fn plain_folder(&self, path: &str) -> Result<PathBuf> {
        let root = real(path).filter(|root| root.is_dir());
        let root = root.ok_or_else(|| refused(409, "La carpeta local no está disponible."))?;
        let mut commands = self.commands.clone();
        commands.environment.insert("LC_ALL".into(), "C".into());
        let arguments = ["-C".as_ref(), root.as_os_str(), "rev-parse".as_ref()];
        let arguments = [&arguments[..], &["--git-dir".as_ref()]].concat();
        let told = commands.run("git", &arguments, LOOK).await;
        let told = told.map_err(|_: Mute| {
            refused(
                503,
                "No se pudo ejecutar Git para verificar la carpeta. Reintentá cuando Git esté \
                 disponible.",
            )
        })?;
        let message = "La ruta pertenece a un repositorio Git pero no es un worktree disponible.";
        check(told.code != Some(0), message, 409)?;
        // What Git says of a repository that it cannot find is not the same in every version.
        for folder in root.ancestors() {
            let marked = match fs::symlink_metadata(folder.join(".git")) {
                Ok(_) => true,
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(_) => {
                    let message = "No se pudo verificar el marcador Git de la carpeta.";
                    return Err(refused(500, message));
                }
            };
            let message = "La carpeta pertenece a un repositorio Git inválido. Reparalo antes de \
                           continuar; no se crea un espacio virtual.";
            check(!marked, message, 409)?;
        }
        let none = told.errors.to_ascii_lowercase();
        let message = "Git no confirmó una carpeta sin repositorio. Revisá permisos y el estado \
                       del repositorio antes de crear un espacio virtual.";
        check(none.contains("not a git repository"), message, 409)?;
        Ok(root)
    }

    fn manifest(&self, root: &str) -> PathBuf {
        let name = format!("{}.json", sha256(root.as_bytes()));
        self.directory.join(MANIFESTS).join(name)
    }

    async fn virtual_folder(&self, path: &str) -> Result<Workspace> {
        let root = shown(&self.plain_folder(path).await?);
        match fs::read(self.manifest(&root)) {
            Ok(kept) => serde_json::from_slice(&kept).map_err(broken),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Workspace {
                id: format!("hub-virtual:{}", encode(&root)),
                repo_id: format!("virtual:{}", encode(&root)),
                head: VIRTUAL.into(),
                kind: Some(VIRTUAL.into()),
                source_path: Some(root.clone()),
                path: root,
            }),
            Err(error) => Err(broken(error)),
        }
    }

    async fn git(&self, folder: &str, arguments: &[&str]) -> Result<String> {
        let arguments = [&["-C", folder], arguments].concat();
        self.commands.ask("git", &arguments).await
    }

    /// The one with this identifier, or the one that holds this path.
    pub async fn find(&self, id: &str) -> Result<Workspace> {
        let invalid = || refused(400, "Identificador de worktree del Hub inválido.");
        check(is_safe(id), &invalid().message, 400)?;
        if let Some(token) = id.strip_prefix("hub-virtual:") {
            let path = decode(token).filter(|path| is_absolute(path));
            let path = path.ok_or_else(|| refused(400, "Identificador virtual inválido."))?;
            return self.virtual_folder(&path).await;
        }
        let named = id.strip_prefix("hub:");
        let path = match named {
            Some(token) => decode(token).filter(|_| !token.is_empty()),
            None => Some(id.to_owned()),
        };
        let path = path.ok_or_else(invalid)?;
        let message = "El Hub necesita una ruta absoluta de un worktree Git local.";
        check(is_safe(&path) && is_absolute(&path), message, 409)?;
        let missing = "El worktree Git no está disponible en esta computadora.";
        let resolved = realpath_promises(Path::new(&path)).map_err(|_| refused(409, missing))?;
        let resolved = shown(&resolved);
        let Ok(inside) = self
            .git(&resolved, &["rev-parse", "--is-inside-work-tree"])
            .await
        else {
            let folder = self.virtual_folder(&resolved).await?;
            let message = "El worktree Git dejó de estar disponible.";
            check(named.is_none(), message, 409)?;
            return Ok(folder);
        };
        let message = "La ruta Git no es un worktree disponible.";
        check(inside == "true", message, 409)?;
        let top = self
            .git(&resolved, &["rev-parse", "--show-toplevel"])
            .await?;
        let head = self
            .git(&resolved, &["rev-parse", "--verify", "HEAD"])
            .await;
        let head = head.map_err(|_| {
            refused(
                409,
                "Git no confirmó HEAD. El repositorio necesita una revisión válida y accesible; no \
                 se reemplaza por un espacio virtual.",
            )
        })?;
        let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let common = self.git(&resolved, &common).await?;
        let on_disk = |path: &str| realpath_promises(Path::new(path)).ok();
        let message = "Git no confirmó el worktree y su revisión.";
        let places = on_disk(&top).zip(on_disk(&common));
        let places = places.filter(|_| is_revision(&head));
        let (root, common) = places.ok_or_else(|| refused(409, message))?;
        let root = shown(&root);
        let own = format!("hub:{}", encode(&root));
        let message = "El identificador del Hub no corresponde al worktree real.";
        check(named.is_none() || id == own, message, 409)?;
        Ok(Workspace {
            id: own,
            path: root,
            repo_id: format!("hub-repo:{}", encode(&shown(&common))),
            head,
            kind: None,
            source_path: None,
        })
    }

    /// The same one as when it was looked at, unless the revision it is in does not matter.
    pub async fn unchanged(&self, known: &Workspace, at_any_revision: bool) -> Result<Workspace> {
        let now = self.find(&known.id).await?;
        let same = now.is_same_place(known) && (at_any_revision || now.head == known.head);
        let message = "El worktree cambió desde la propuesta. Prepará un nuevo plan antes de crear \
                       recursos.";
        check(same, message, 409)?;
        Ok(now)
    }

    /// The commit from which the members begin, which has to be named whole.
    pub async fn base(&self, parent: &Workspace, base: &str) -> Result<String> {
        if parent.is_virtual() {
            let message = "Un espacio virtual sólo admite la base virtual.";
            check(base == VIRTUAL, message, 409)?;
            return Ok(base.to_owned());
        }
        let message = "La base debe ser el hash completo de un commit del repositorio.";
        check(is_revision(base), message, 400)?;
        let commit = format!("{base}^{{commit}}");
        let found = self
            .git(&parent.path, &["rev-parse", "--verify", &commit])
            .await;
        let found = found.map_err(|_| {
            refused(
                409,
                "La revisión base no es un commit disponible en el repositorio. Actualizá las \
                 referencias y prepará el plan con el hash elegido; no lo sustituyas por HEAD.",
            )
        })?;
        let message = "La base no identifica un commit exacto.";
        check(found.eq_ignore_ascii_case(base), message, 409)?;
        Ok(found)
    }

    pub async fn create(&self, parent: &Workspace, name: &str, base: &str) -> Result<Workspace> {
        check(is_name(name), "Nombre de worktree inválido.", 400)?;
        let parent = self.unchanged(parent, false).await?;
        let base = self.base(&parent, base).await?;
        if parent.is_virtual() {
            return self.new_folder(&parent).map_err(broken);
        }
        let trees = self.directory.join(WORK_TREES);
        fs::create_dir_all(&trees).map_err(broken)?;
        let trees = realpath_promises(&trees).map_err(broken)?;
        let unique = new_id();
        let path = trees.join(&unique);
        let (named, branch) = (shown(&path), format!("hub/{unique}"));
        let arguments = ["-C", &parent.path, "worktree", "add", "-b", &branch];
        let arguments = [&arguments[..], &[&named, &base]].concat();
        let made = self.commands.ask_within("git", &arguments, CHECKOUT);
        made.await?;
        let child = self.find(&named).await?;
        let expected = child.path == named
            && child.repo_id == parent.repo_id
            && child.head == base
            && child.id != parent.id;
        let message = "Git no confirmó el worktree hijo esperado. Conservá los recursos e \
                       inspeccioná el resultado.";
        check(expected, message, 502)?;
        #[cfg(unix)]
        let template = {
            use super::dependencies::clone;
            let source = Path::new(&parent.path);
            let copied = clone(&self.commands, &self.directory, source, &path).await;
            copied.ok().flatten()
        };
        #[cfg(windows)]
        let template: Option<String> = None;
        let (dev, ino) = identity(&path).map_err(broken)?;
        let owner = Owner {
            template: template.map_or(json!(false), Value::String),
            id: child.id.clone(),
            source: parent.path,
            repo: child.repo_id.clone(),
            dev,
            ino,
        };
        let owner = serde_json::to_string(&owner).map_err(broken)?;
        keep(&trees.join(format!("{unique}.owner")), &owner).map_err(broken)?;
        Ok(child)
    }

    fn new_folder(&self, parent: &Workspace) -> io::Result<Workspace> {
        let path = self.directory.join(FOLDERS).join(new_id());
        fs::create_dir_all(&path)?;
        let root = shown(&realpath_promises(&path)?);
        let source = parent.source_path.as_ref().unwrap_or(&parent.path);
        let child = Workspace {
            id: format!("hub-virtual:{}", encode(&root)),
            repo_id: parent.repo_id.clone(),
            head: VIRTUAL.into(),
            kind: Some(VIRTUAL.into()),
            source_path: Some(source.clone()),
            path: root,
        };
        fs::create_dir_all(self.directory.join(MANIFESTS))?;
        keep(&self.manifest(&child.path), &serde_json::to_string(&child)?)?;
        Ok(child)
    }

    /// Takes away a working tree that the hub made, when it holds nothing of anybody and nobody
    /// is in it. Gives what happened.
    #[cfg(unix)]
    pub async fn retire(&self, workspace: &Workspace, closed: Ask<'_>) -> Result<&'static str> {
        let path = Path::new(&workspace.path);
        let unique = path.file_name().map(|name| name.to_string_lossy());
        let unique = unique.unwrap_or_default();
        let digit = |letter: u8| matches!(letter, b'0'..=b'9' | b'a'..=b'f' | b'-');
        if unique.len() != 36 || !unique.bytes().all(digit) {
            return Ok("unsupported");
        }
        let trees = realpath_promises(&self.directory.join(WORK_TREES)).map_err(broken)?;
        if path != trees.join(&*unique) {
            return Ok("foreign");
        }
        let marker = PathBuf::from(format!("{}.owner", workspace.path));
        if !fs::symlink_metadata(&marker).map_err(broken)?.is_file() {
            return Ok("unowned");
        }
        let owner = fs::read(&marker).map_err(broken)?;
        let owner: Owner = serde_json::from_slice(&owner).map_err(broken)?;
        let named = workspace.id == owner.id && workspace.repo_id == owner.repo;
        if !named
            || !self.is_still(workspace, &owner, &unique).await?
            || self.find(&owner.source).await?.repo_id != owner.repo
        {
            return Ok("identity");
        }
        if !closed().await {
            return Ok("open");
        }
        if let Some(why) = self.in_use(path).await {
            return Ok(why);
        }
        if !self.is_clean(path, &owner.template).await? {
            return Ok("dirty");
        }
        if !self.is_still(workspace, &owner, &unique).await? || !closed().await {
            return Ok("changed");
        }
        let arguments = ["worktree", "remove", workspace.path.as_str()];
        self.git(&owner.source, &arguments).await?;
        let _ = fs::remove_file(&marker);
        Ok("removed")
    }

    #[cfg(windows)]
    pub async fn retire(&self, _: &Workspace, _: Ask<'_>) -> Result<&'static str> {
        Ok("unsupported")
    }

    /// The folder that the hub made, in its own branch.
    #[cfg(unix)]
    async fn is_still(&self, workspace: &Workspace, owner: &Owner, unique: &str) -> Result<bool> {
        let path = Path::new(&workspace.path);
        let (dev, ino) = identity(path).map_err(broken)?;
        if dev != owner.dev || ino != owner.ino {
            return Ok(false);
        }
        if realpath_promises(path).map_err(broken)? != path
            || self.find(&workspace.path).await?.repo_id != workspace.repo_id
        {
            return Ok(false);
        }
        let branch = self.git(&workspace.path, &["symbolic-ref", "HEAD"]).await?;
        Ok(branch == format!("refs/heads/hub/{unique}"))
    }

    /// Why it cannot be said that no program works in it.
    #[cfg(unix)]
    async fn in_use(&self, path: &Path) -> Option<&'static str> {
        let program = match cfg!(target_os = "macos") {
            true => "/usr/sbin/lsof",
            false => "lsof",
        };
        let arguments = ["-a", "-d", "cwd", "-Fp", "+D"].map(std::ffi::OsStr::new);
        let arguments = [&arguments[..], &[path.as_os_str()]].concat();
        match self.commands.run(program, &arguments, LIMIT).await {
            Ok(told) if told.code == Some(0) => Some("busy"),
            Ok(told)
                if told.code == Some(1) && told.output.is_empty() && told.errors.is_empty() =>
            {
                None
            }
            _ => Some("unknown"),
        }
    }

    /// Whether it only has what was committed and the dependencies that the hub put there.
    #[cfg(unix)]
    async fn is_clean(&self, path: &Path, template: &Value) -> Result<bool> {
        let arguments = [
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=none",
        ];
        let arguments = arguments.map(std::ffi::OsStr::new);
        let whole = [&["-C".as_ref(), path.as_os_str()], &arguments[..]].concat();
        let told = self.commands.run("git", &whole, LIMIT).await;
        let told = told.ok().filter(|told| told.code == Some(0));
        let told = told.ok_or_else(ContractError::internal)?;
        Ok(told.errors.is_empty()
            && match told.output.as_str() {
                "" => true,
                "!! node_modules/\n" => {
                    super::dependencies::is_untouched(&self.directory, path, template).await
                }
                _ => false,
            })
    }
}
