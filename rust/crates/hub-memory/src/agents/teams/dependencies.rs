//! The dependencies of npm of a new working tree, copied from the one it comes from. Only as clones
//! of APFS and through a template that nobody writes: no tree can change those of another.

use std::fs::{self, Metadata, Permissions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hub_contracts::core::sha256;
use hub_js::path::{is_absolute, realpath_promises, resolve};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::commands::Commands;
use crate::data::new_id;
use crate::log::private_folder;

const TEMPLATES: &str = "fleet-dependencies";
const QUESTION: Duration = Duration::from_secs(3);
const COPY: Duration = Duration::from_secs(120);

fn unfit(reason: &'static str) -> io::Error {
    io::Error::other(reason)
}

/// `.env` and those that begin like it: they are of whoever wrote them.
fn is_private(name: &str) -> bool {
    name.strip_prefix(".env")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

fn mode(info: &Metadata) -> u32 {
    info.permissions().mode() & 0o555
}

fn is_there(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Only,
    /// Leaves everything without permission to write.
    Seal,
    /// Leaves everything for its owner.
    Own,
}

/// Fails when something in `folder` is not for a copy: private, or outside of `root`.
fn inspect(root: &Path, folder: &Path, look: Look) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        if is_private(&entry.file_name().to_string_lossy()) {
            return Err(unfit("private_dependency_file"));
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            let inside = resolve(&folder.join(&target))?;
            if is_absolute(&target) || inside == root || !inside.starts_with(root) {
                return Err(unfit("external_dependency"));
            }
            continue;
        }
        if kind.is_dir() {
            inspect(root, &path, look)?;
        } else if !kind.is_file() {
            return Err(unfit("unknown_dependency"));
        }
        if look != Look::Only {
            let info = fs::symlink_metadata(&path)?;
            if info.is_symlink() {
                return Err(unfit("changed_dependency"));
            }
            let write = if look == Look::Own { 0o200 } else { 0 };
            fs::set_permissions(&path, Permissions::from_mode(mode(&info) | write))?;
        }
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let done = tokio::task::spawn_blocking(work).await;
    done.unwrap_or_else(|_| Err(unfit("worker_lost")))
}

/// Whether the installed packages are exactly those that both trees ask for. Gives what they ask.
fn asked_by_both(source: &Path, target: &Path) -> io::Result<Option<Vec<u8>>> {
    let modules = source.join("node_modules");
    let installed = modules.join(".package-lock.json");
    let (own, other) = (
        target.join("package-lock.json"),
        source.join("package-lock.json"),
    );
    for path in [&own, &other, &installed] {
        if !fs::symlink_metadata(path)?.is_file() {
            return Ok(None);
        }
    }
    let lock = fs::read(&own)?;
    if lock != fs::read(&other)? {
        return Ok(None);
    }
    let packages = |bytes: &[u8]| -> io::Result<Value> {
        let mut read: Value = serde_json::from_slice(bytes)?;
        Ok(read["packages"].take())
    };
    let (expected, installed) = (packages(&lock)?, packages(&fs::read(&installed)?)?);
    let installed = installed.as_object();
    let installed = installed.ok_or_else(|| unfit("unknown_dependency"))?;
    let same = installed.iter().all(|(name, package)| {
        let expected = &expected[name];
        let agree = |key: &str| expected[key] == package[key];
        expected.is_object() && agree("version") && agree("integrity")
    });
    Ok(same.then_some(lock))
}

async fn on_apfs(commands: &Commands, folder: &Path) -> io::Result<bool> {
    let folder = folder.to_string_lossy();
    let ask = |program: &'static str, arguments: Vec<String>| async move {
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let told = commands.ask_within(program, &arguments, QUESTION).await;
        told.map_err(io::Error::other)
    };
    let told = ask("/bin/df", vec!["-P".into(), folder.into_owned()]).await?;
    let device = told.lines().nth(1).and_then(|line| line.split(' ').next());
    let device = device.unwrap_or_default().to_owned();
    let number = device.strip_prefix("/dev/disk").unwrap_or_default();
    let known = |letter: u8| letter == b's' || letter.is_ascii_digit();
    if number.is_empty() || !number.bytes().all(known) {
        return Ok(false);
    }
    let arguments = vec!["info".into(), "-plist".into(), device];
    let told = ask("/usr/sbin/diskutil", arguments).await?;
    let kind = told.split("<key>FilesystemType</key>").nth(1);
    Ok(kind.is_some_and(|rest| rest.trim_start().starts_with("<string>apfs</string>")))
}

async fn copy(commands: &Commands, from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
    let copied = commands
        .ask_within("/bin/cp", &["-cR", &from, &to], COPY)
        .await;
    copied.map(|_| ()).map_err(io::Error::other)
}

/// Takes away a copy that stayed halfway, also what has no permission to be written.
fn discard(path: &Path) {
    fn open(path: &Path) {
        let Ok(info) = fs::symlink_metadata(path) else {
            return;
        };
        if info.is_dir() {
            let mode = info.permissions().mode() | 0o700;
            let _ = fs::set_permissions(path, Permissions::from_mode(mode));
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                open(&entry.path());
            }
        }
    }
    open(path);
    let _ = fs::remove_dir_all(path);
}

/// Gives the name of the template it was made from, or nothing if there is nothing to copy.
pub(super) async fn clone(
    commands: &Commands,
    directory: &Path,
    source: &Path,
    target: &Path,
) -> io::Result<Option<String>> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let modules = source.join("node_modules");
    if !fs::symlink_metadata(&modules)?.is_dir() || !on_apfs(commands, target).await? {
        return Ok(None);
    }
    let own = target.join("node_modules");
    let (from, to) = (source.to_owned(), target.to_owned());
    let lock = blocking(move || match is_there(&to.join("node_modules"))? {
        true => Ok(None),
        false => asked_by_both(&from, &to),
    });
    let Some(mut named) = lock.await? else {
        return Ok(None);
    };
    let machine = json!([
        source.to_string_lossy(),
        std::env::consts::OS,
        std::env::consts::ARCH
    ]);
    named.extend(machine.to_string().into_bytes());
    let key = sha256(&named);
    let templates = directory.join(TEMPLATES);
    private_folder(&templates)?;
    let root = realpath_promises(&templates)?;
    let template = root.join(&key);
    if !is_there(&template)? {
        let stage = root.join(new_id());
        let made = seal(commands, source, &root, &stage, &template).await;
        if made.is_err() {
            blocking(move || {
                discard(&stage);
                Ok(())
            })
            .await?;
        }
        made?;
    }
    let info = fs::symlink_metadata(&template)?;
    if !info.is_dir() || info.permissions().mode() & 0o222 != 0 {
        return Ok(None);
    }
    let around = target.parent().unwrap_or(target).to_owned();
    let temporary = around.join(format!(".dependencies-{}", new_id()));
    let placed = match copy(commands, &template, &temporary).await {
        Ok(()) => {
            let temporary = temporary.clone();
            blocking(move || {
                fs::set_permissions(&temporary, Permissions::from_mode(0o700))?;
                inspect(&around, &temporary, Look::Own)?;
                if is_there(&own)? {
                    return Ok(false);
                }
                fs::rename(&temporary, &own)?;
                Ok(true)
            })
            .await
        }
        Err(error) => Err(error),
    };
    blocking(move || {
        discard(&temporary);
        Ok(())
    })
    .await?;
    Ok(placed?.then_some(key))
}

async fn seal(
    commands: &Commands,
    source: &Path,
    root: &Path,
    stage: &Path,
    template: &Path,
) -> io::Result<()> {
    let (from, modules) = (source.to_owned(), source.join("node_modules"));
    let look = move || inspect(&from, &modules, Look::Only);
    blocking(look).await?;
    copy(commands, &source.join("node_modules"), stage).await?;
    let [root, stage, template] = [root, stage, template].map(PathBuf::from);
    blocking(move || {
        inspect(&root, &stage, Look::Seal)?;
        fs::set_permissions(&stage, Permissions::from_mode(0o500))?;
        fs::rename(&stage, &template)
    })
    .await
}

fn fingerprint(folder: &Path) -> io::Result<[u8; 32]> {
    let entries = fs::read_dir(folder)?;
    let mut names = entries
        .map(|entry| Ok(entry?.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    let mut hash = Sha256::new();
    for name in names {
        let shown = name.to_string_lossy();
        if is_private(&shown) {
            return Err(unfit("private_dependency_file"));
        }
        let path = folder.join(&name);
        let info = fs::symlink_metadata(&path)?;
        let what = if info.is_symlink() {
            json!(["link", fs::read_link(&path)?.to_string_lossy()])
        } else if info.is_dir() {
            json!(["dir", fingerprint(&path)?])
        } else if info.is_file() && info.nlink() == 1 {
            json!(["file", info.len()])
        } else {
            return Err(unfit("unknown_dependency"));
        };
        hash.update(json!([shown, mode(&info), what]).to_string());
        if info.is_file() {
            let mut file = fs::File::open(&path)?;
            let mut piece = [0_u8; 65_536];
            loop {
                match file.read(&mut piece)? {
                    0 => break,
                    read => hash.update(&piece[..read]),
                }
            }
        }
    }
    Ok(hash.finalize().into())
}

/// Whether the dependencies of `folder` are still those that the template `key` gave it.
pub(super) async fn is_untouched(directory: &Path, folder: &Path, key: &Value) -> bool {
    let Some(key) = key.as_str() else {
        return false;
    };
    let digit = |letter: u8| matches!(letter, b'0'..=b'9' | b'a'..=b'f');
    if key.len() != 64 || !key.bytes().all(digit) {
        return false;
    }
    let template = directory.join(TEMPLATES).join(key);
    let installed = folder.join("node_modules");
    let same = blocking(move || {
        let folders = [&template, &installed];
        for folder in folders {
            if !fs::symlink_metadata(folder)?.is_dir() {
                return Ok(false);
            }
        }
        Ok(fingerprint(&template)? == fingerprint(&installed)?)
    });
    same.await.unwrap_or(false)
}
