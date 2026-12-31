//! `gateway-runtime.ts` (macOS): a versioned copy of the bundle that the MCP gateways, the hooks
//! and the launchers run from, apart from the one in `/Applications` that an update replaces.
//!
//! ```text
//! <state>/runtime/versions/<version>/<App>.app   copy (clonefile) of every version started
//! <state>/runtime/current                        link to the one in force, renamed over
//! <state>/runtime/bin/agenthub-node              stable sh launcher; reads `current` every time
//! <state>/runtime/state.json                     { current, previous }
//! ```
//!
//! A gateway already running stays on its copy; new processes enter through the launcher.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hub_js::JsValue;

use crate::Error;
use crate::command::Runner;

/// Changes when the script does.
pub const LAUNCHER_VERSION_LINE: &str = "# agenthub-node v1";
const LSOF_LIMIT: Duration = Duration::from_secs(20);
const BUNDLE_MARKER: &str = "/Contents/MacOS/";
const FSYNC_THREADS: usize = 32;
const EVIDENCE_KEPT: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const INVALID_KEPT: Duration = Duration::from_secs(24 * 60 * 60);
const OWNER: &str = ".runtime-owner";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimePaths {
    pub root: PathBuf,
    pub versions: PathBuf,
    pub current: PathBuf,
    pub bin: PathBuf,
    pub launcher: PathBuf,
    pub state: PathBuf,
}

pub fn runtime_paths(state_dir: &Path) -> RuntimePaths {
    let root = state_dir.join("runtime");
    RuntimePaths {
        versions: root.join("versions"),
        current: root.join("current"),
        bin: root.join("bin"),
        launcher: root.join("bin").join("agenthub-node"),
        state: root.join("state.json"),
        root,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeState {
    pub current: Option<String>,
    pub previous: Option<String>,
}

/// A version that can name a folder.
pub fn is_safe_version(version: &str) -> bool {
    version.len() <= 64
        && version
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+_-".contains(&byte))
}

/// The bundle that an executable is in.
pub fn bundle_of(executable: &Path) -> Option<PathBuf> {
    let text = executable.to_str()?;
    let at = text.find(BUNDLE_MARKER).filter(|at| *at > 0)?;
    Some(PathBuf::from(&text[..at]))
}

/// The executable of the copy of a version, to start processes without depending on
/// `/Applications`.
pub fn runtime_binary(state_dir: &Path, version: &str, executable: &Path) -> Option<PathBuf> {
    let bundle = bundle_of(executable)?;
    let bundle = bundle.file_name()?.to_str()?.to_owned();
    let program = executable.file_name()?;
    runtime_bundle(state_dir, version, &bundle)
        .map(|bundle| bundle.join("Contents").join("MacOS").join(program))
}

pub fn runtime_bundle(state_dir: &Path, version: &str, app_name: &str) -> Option<PathBuf> {
    is_safe_version(version).then(|| {
        runtime_paths(state_dir)
            .versions
            .join(version)
            .join(app_name)
    })
}

/// The helper of the atomic swap that every version carries.
pub fn swap_helper(state_dir: &Path, version: &str, app_name: &str) -> Option<PathBuf> {
    let bundle = runtime_bundle(state_dir, version, app_name)?;
    Some(
        bundle
            .join("Contents")
            .join("Resources")
            .join("bin")
            .join("agenthub-swap"),
    )
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// The stable launcher: picks the version in force on every run, and tries for some 3 s when
/// `current` is changing. The same script as 1.0.x, which the new bundle also answers to.
pub fn launcher_script(app_name: &str, executable: &str) -> String {
    [
        "#!/bin/sh",
        LAUNCHER_VERSION_LINE,
        "# Lanzador estable de Agent Hub: resuelve la versión vigente una sola vez por proceso y \
         ejecuta con rutas concretas.",
        &format!("app_name={}", shell_quote(app_name)),
        &format!("executable={}", shell_quote(executable)),
        r#"root="$(cd "$(dirname "$0")/.." && pwd -P)""#,
        "i=0",
        r#"while [ "$i" -lt 30 ]; do"#,
        r#"  current="$(cd "$root/current" 2>/dev/null && pwd -P)""#,
        r#"  app="$current/$app_name""#,
        r#"  bin="$app/Contents/MacOS/$executable""#,
        r#"  entry="$app/Contents/Resources/app/desktop/dist/entry.js""#,
        r#"  if [ -n "$current" ] && [ -x "$bin" ] && [ -f "$entry" ]; then"#,
        r#"    ELECTRON_RUN_AS_NODE=1 exec "$bin" "$entry" "$@""#,
        "  fi",
        "  i=$((i + 1))",
        "  sleep 0.1",
        "done",
        r#"echo "Agent Hub: no hay una versión del runtime disponible" >&2"#,
        "exit 127",
        "",
    ]
    .join("\n")
}

fn sync(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

/// Makes a tree durable, without following links: a cut afterwards leaves no half bundle.
fn sync_tree(root: &Path) -> io::Result<()> {
    let mut files = Vec::new();
    let mut folders = vec![root.to_owned()];
    let mut next = 0;
    while next < folders.len() {
        for entry in fs::read_dir(&folders[next])? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                files.push(entry.path());
            }
        }
        next += 1;
    }
    let share = files.len().div_ceil(FSYNC_THREADS).max(1);
    std::thread::scope(|scope| {
        let threads: Vec<_> = files
            .chunks(share)
            .map(|chunk| scope.spawn(move || chunk.iter().try_for_each(|file| sync(file))))
            .collect();
        threads.into_iter().try_for_each(|thread| {
            thread
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("fsync")))
        })
    })?;
    // Children before their folder.
    folders.iter().rev().try_for_each(|folder| sync(folder))
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis())
}

fn temporary_beside(path: &Path) -> Result<PathBuf, Error> {
    let mut random = [0; 4];
    getrandom::fill(&mut random).map_err(|error| Error::Io(io::Error::other(error.to_string())))?;
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".tmp-{}-{:08x}",
        std::process::id(),
        u32::from_be_bytes(random)
    ));
    Ok(PathBuf::from(name))
}

fn write_atomic(path: &Path, content: &str, mode: u32) -> Result<(), Error> {
    let temporary = temporary_beside(path)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    let mut file = options.open(&temporary)?;
    file.write_all(content.as_bytes())?;
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    file.sync_all()?;
    drop(file);
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(temporary);
        return Err(error.into());
    }
    if let Some(folder) = path.parent() {
        sync(folder)?;
    }
    Ok(())
}

/// Nothing there counts as removed. A link is removed, not what it points to.
fn remove(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

fn make_folder(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn arguments<const N: usize>(values: [&std::ffi::OsStr; N]) -> Vec<OsString> {
    values.map(OsString::from).to_vec()
}

/// Whether the copy is a whole bundle of that version: executable, `entry.js`, the version of its
/// `Info.plist` and a strict signature.
pub async fn copy_is_valid(
    runner: &dyn Runner,
    app: &Path,
    executable: &std::ffi::OsStr,
    version: &str,
    verify_signature: bool,
) -> bool {
    let contents = app.join("Contents");
    let plist = contents.join("Info.plist");
    let entry = contents.join("Resources/app/desktop/dist/entry.js");
    let required = [
        contents.join("MacOS").join(executable),
        plist.clone(),
        entry,
    ];
    if !required.iter().all(|file| file.is_file()) {
        return false;
    }
    let print = arguments([
        "-c".as_ref(),
        "Print :CFBundleShortVersionString".as_ref(),
        plist.as_os_str(),
    ]);
    let found = runner.run("/usr/libexec/PlistBuddy", print).await;
    if !found.is_ok_and(|found| found.trim() == version) {
        return false;
    }
    if !verify_signature {
        return true;
    }
    let verify = arguments([
        "--verify".as_ref(),
        "--deep".as_ref(),
        "--strict".as_ref(),
        app.as_os_str(),
    ]);
    runner.run("/usr/bin/codesign", verify).await.is_ok()
}

/// Without a file (a new installation) it is empty; a file that cannot be read for sure is an error.
pub fn read_state(state_dir: &Path) -> Result<RuntimeState, Error> {
    let raw = match fs::read(runtime_paths(state_dir).state) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(RuntimeState::default()),
        Err(_) => {
            return Err(Error::RuntimeState(
                "No se pudo leer el estado del runtime".to_owned(),
            ));
        }
    };
    let broken = |what: &str| Error::RuntimeState(format!("El estado del runtime {what}"));
    let parsed =
        hub_js::parse(&String::from_utf8_lossy(&raw)).map_err(|_| broken("está corrupto"))?;
    let (Some(current), Some(previous)) = (parsed.get("current"), parsed.get("previous")) else {
        return Err(broken("tiene una forma inválida"));
    };
    let field = |value: &JsValue| match value {
        JsValue::Null => Ok(None),
        _ => value
            .as_str_units()
            .map(hub_js::JsString::to_string_lossy)
            .filter(|version| is_safe_version(version))
            .map(Some)
            .ok_or_else(|| broken("tiene una versión inválida")),
    };
    Ok(RuntimeState {
        current: field(current)?,
        previous: field(previous)?,
    })
}

/// A state that cannot be read is set aside as evidence, which blocks the collection; the runtime
/// goes on without `previous`.
fn read_or_set_aside(state_dir: &Path) -> Result<RuntimeState, Error> {
    match read_state(state_dir) {
        Err(Error::RuntimeState(_)) => {
            let paths = runtime_paths(state_dir);
            let mut aside = paths.state.clone().into_os_string();
            aside.push(format!(".corrupt-{}", now_ms()));
            fs::rename(&paths.state, aside)?;
            sync(&paths.root)?;
            Ok(RuntimeState::default())
        }
        read => read,
    }
}

fn point_current(paths: &RuntimePaths, version: &str) -> Result<(), Error> {
    let temporary = temporary_beside(&paths.current)?;
    std::os::unix::fs::symlink(Path::new("versions").join(version), &temporary)?;
    if let Err(error) = fs::rename(&temporary, &paths.current) {
        let _ = fs::remove_file(temporary);
        return Err(error.into());
    }
    sync(&paths.root)?;
    Ok(())
}

pub struct Ensure<'a> {
    pub state_dir: &'a Path,
    /// The executable of the app that starts.
    pub executable: &'a Path,
    pub version: &'a str,
    pub runner: &'a dyn Runner,
    pub verify_signature: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ensured {
    pub launcher: PathBuf,
    pub version_folder: PathBuf,
    pub app: PathBuf,
    pub cloned: bool,
}

/// Leaves the runtime of the version that starts ready and in force. `None` when it does not apply:
/// not macOS or not a bundle. Idempotent.
pub async fn ensure(ensure: Ensure<'_>) -> Result<Option<Ensured>, Error> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let Some(bundle) = bundle_of(ensure.executable).filter(|_| is_safe_version(ensure.version))
    else {
        return Ok(None);
    };
    let (Some(app_name), Some(executable)) = (bundle.file_name(), ensure.executable.file_name())
    else {
        return Ok(None);
    };
    let paths = runtime_paths(ensure.state_dir);
    let version_folder = paths.versions.join(ensure.version);
    let app = version_folder.join(app_name);
    make_folder(&paths.versions)?;
    make_folder(&paths.bin)?;

    let valid = |app: PathBuf| async move {
        copy_is_valid(
            ensure.runner,
            &app,
            executable,
            ensure.version,
            ensure.verify_signature,
        )
        .await
    };
    let mut cloned = false;
    // Started again by the watchdog from a copy of the runtime, that copy is the version.
    let in_runtime = bundle
        .strip_prefix(&paths.versions)
        .ok()
        .map(Path::to_owned);
    let mut usable = false;
    if let Some(inside) = &in_runtime {
        let exact = Path::new(ensure.version).join(app_name);
        // The app runs from it: it is neither moved nor removed, and not promoted if it fails.
        if inside.as_os_str() != exact.as_os_str() || !valid(bundle.clone()).await {
            return Err(Error::RuntimeCopyInvalid(bundle));
        }
        usable = true;
    } else if version_folder.exists() {
        usable = valid(app.clone()).await;
        // Neither promoted nor removed: set aside as evidence and cloned again.
        if !usable {
            let mut aside = version_folder.clone().into_os_string();
            aside.push(format!(".invalid-{}", now_ms()));
            fs::rename(&version_folder, aside)?;
        }
    }
    if !usable {
        let staging = temporary_beside(&version_folder)?;
        remove(&staging)?;
        make_folder(&staging)?;
        let cloning = clone(
            &ensure,
            &bundle,
            &staging,
            &version_folder,
            app_name,
            &valid,
        );
        if let Err(error) = cloning.await {
            let _ = remove(&staging);
            return Err(error);
        }
        sync(&paths.versions)?;
        cloned = true;
    }

    let script = launcher_script(&app_name.to_string_lossy(), &executable.to_string_lossy());
    if fs::read(&paths.launcher).ok().as_deref() != Some(script.as_bytes()) {
        write_atomic(&paths.launcher, &script, 0o755)?;
    }

    let state = read_or_set_aside(ensure.state_dir)?;
    let current = ensure.version.to_owned();
    let folder = match &in_runtime {
        Some(_) => bundle
            .parent()
            .map_or_else(|| version_folder.clone(), Path::to_owned),
        None => version_folder.clone(),
    };
    let changes = state.current.as_ref() != Some(&current);
    // A copy that was already there may come from a start cut before it was durable.
    if !cloned && changes {
        sync_tree(&folder)?;
    }
    point_current(&paths, &current)?;
    if changes {
        let previous = state.current.map_or(JsValue::Null, |previous| {
            JsValue::String(previous.as_str().into())
        });
        let next = JsValue::Object(vec![
            ("current".into(), JsValue::String(current.as_str().into())),
            ("previous".into(), previous),
        ]);
        write_atomic(&paths.state, &hub_js::stringify(&next), 0o600)?;
    }
    Ok(Some(Ensured {
        launcher: paths.launcher,
        version_folder: folder,
        app: if in_runtime.is_some() { bundle } else { app },
        cloned,
    }))
}

/// Clones the bundle into `staging` and publishes it as the folder of the version.
async fn clone<F: Future<Output = bool>>(
    ensure: &Ensure<'_>,
    bundle: &Path,
    staging: &Path,
    version_folder: &Path,
    app_name: &std::ffi::OsStr,
    valid: &impl Fn(PathBuf) -> F,
) -> Result<(), Error> {
    let staged = staging.join(app_name);
    // clonefile on APFS is at once and takes no space; `ditto` for other volumes.
    let copy = arguments(["-cR".as_ref(), bundle.as_os_str(), staged.as_os_str()]);
    if ensure.runner.run("/bin/cp", copy).await.is_err() {
        remove(&staged)?;
        let copy = arguments([bundle.as_os_str(), staged.as_os_str()]);
        let copied = ensure.runner.run("/usr/bin/ditto", copy).await;
        copied.map_err(|failed| Error::Command(failed.message))?;
    }
    if !valid(staged).await {
        return Err(Error::Command(
            "La copia del runtime no es un bundle válido de esta versión".to_owned(),
        ));
    }
    let found = fs::symlink_metadata(staging)?;
    let text = |value: String| JsValue::String(value.as_str().into());
    let owner = JsValue::Object(vec![
        ("version".into(), text(ensure.version.to_owned())),
        (
            "dev".into(),
            text(std::os::unix::fs::MetadataExt::dev(&found).to_string()),
        ),
        (
            "ino".into(),
            text(std::os::unix::fs::MetadataExt::ino(&found).to_string()),
        ),
    ]);
    write_atomic(&staging.join(OWNER), &hub_js::stringify(&owner), 0o600)?;
    // Durable before it is published.
    sync_tree(staging)?;
    fs::rename(staging, version_folder)?;
    Ok(())
}

/// Whether a process has files open under the folder. A doubt counts as in use.
async fn in_use(runner: &dyn Runner, folder: &Path) -> bool {
    let list = arguments([
        "-F".as_ref(),
        "p".as_ref(),
        "+D".as_ref(),
        folder.as_os_str(),
    ]);
    match tokio::time::timeout(LSOF_LIMIT, runner.run("/usr/sbin/lsof", list)).await {
        Ok(Ok(found)) => !found.trim().is_empty(),
        // `lsof` ends with 1 and says nothing when it finds no process.
        Ok(Err(failed)) => {
            !(failed.code == Some(1) && failed.stdout.is_empty() && failed.stderr.is_empty())
        }
        Err(_) => true,
    }
}

/// An entry `.tmp-<pid>-<hex>` whose process is gone.
fn is_abandoned(name: &str) -> bool {
    let Some((_, ending)) = name.rsplit_once(".tmp-") else {
        return false;
    };
    let Some((pid, random)) = ending.split_once('-') else {
        return false;
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let hex = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    digits(pid)
        && hex(random)
        && pid
            .parse()
            .is_ok_and(|pid| !hub_gateway::platform::process_alive(pid))
}

fn names(folder: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(folder)? {
        // A name that is not text is not one of ours.
        if let Ok(name) = entry?.file_name().into_string() {
            names.push(name);
        }
    }
    Ok(names)
}

fn age(path: &Path) -> Duration {
    let modified = fs::metadata(path).and_then(|found| found.modified());
    modified
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .unwrap_or_default()
}

/// Whether the folder of a version is the one that this app cloned there.
fn is_own(path: &Path, entry: &str) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    let owned = || {
        let found = fs::symlink_metadata(path).ok()?;
        if !found.is_dir() || found.dev() == 0 || found.ino() == 0 {
            return None;
        }
        let marker = path.join(OWNER);
        if !fs::symlink_metadata(&marker).ok()?.is_file() {
            return None;
        }
        let record = hub_js::parse(&String::from_utf8_lossy(&fs::read(marker).ok()?)).ok()?;
        let field = |name: &str| Some(record.get(name)?.as_str_units()?.to_string_lossy());
        let version = [".tmp-", ".invalid-"]
            .iter()
            .filter_map(|mark| entry.find(mark))
            .min()
            .map_or(entry, |at| &entry[..at]);
        Some(
            field("dev")? == found.dev().to_string()
                && field("ino")? == found.ino().to_string()
                && field("version")? == version,
        )
    };
    owned().unwrap_or(false)
}

pub struct Collect<'a> {
    pub state_dir: &'a Path,
    /// At the start the evidence and the temporaries are left.
    pub startup: bool,
    /// Other versions to keep, like the one the watchdog needs to go back to.
    pub keep: &'a [String],
    pub runner: &'a dyn Runner,
}

/// Removes the copies that are not in force, previous or asked for, and that no process uses; gives
/// their names. With a state that cannot be read, or a recent evidence of one, nothing is removed.
pub async fn collect(collect: Collect<'_>) -> Result<Vec<String>, Error> {
    sweep(collect, false).await
}

/// [`collect`] that also drops the copies of 1.0.x, kept or previous as they are: after a
/// confirmed start nothing goes back to them. The one in force and the ones in use stay.
pub async fn collect_without_electron(collect: Collect<'_>) -> Result<Vec<String>, Error> {
    sweep(collect, true).await
}

/// Whether the copy in the folder is of the Electron app.
fn holds_electron(folder: &Path) -> bool {
    names(folder).unwrap_or_default().iter().any(|name| {
        let framework = folder
            .join(name)
            .join("Contents/Frameworks/Electron Framework.framework");
        fs::symlink_metadata(framework).is_ok_and(|found| found.is_dir())
    })
}

async fn sweep(collect: Collect<'_>, drop_electron: bool) -> Result<Vec<String>, Error> {
    let paths = runtime_paths(collect.state_dir);
    let state = read_state(collect.state_dir)?;
    let evidence: Vec<String> = names(&paths.root)
        .unwrap_or_default()
        .into_iter()
        .filter(|name| name.starts_with("state.json.corrupt-"))
        .collect();
    if evidence
        .iter()
        .any(|name| age(&paths.root.join(name)) < EVIDENCE_KEPT)
    {
        return Err(Error::RuntimeState(
            "Hay evidencia reciente de un estado del runtime corrupto; el GC queda bloqueado"
                .to_owned(),
        ));
    }
    if !collect.startup {
        for name in &evidence {
            remove(&paths.root.join(name))?;
        }
    }
    let mut removed = Vec::new();
    let Some(current) = &state.current else {
        return Ok(removed);
    };
    let points_to = || {
        fs::read_link(&paths.current).map(|target| {
            target
                .file_name()
                .is_some_and(|name| name == current.as_str())
        })
    };
    if !points_to()? {
        return Ok(removed);
    }
    let kept = |entry: &str| {
        entry == current
            || state.previous.as_deref() == Some(entry)
            || collect.keep.iter().any(|kept| kept == entry)
    };
    // Temporaries of atomic writes (launcher, state, link) of processes that are gone.
    if !collect.startup {
        for folder in [&paths.root, &paths.bin] {
            for name in names(folder).unwrap_or_default() {
                if name.contains(".tmp-") && is_abandoned(&name) {
                    let _ = remove(&folder.join(name));
                }
            }
        }
    }
    for entry in names(&paths.versions).unwrap_or_default() {
        let path = paths.versions.join(&entry);
        let replaced = drop_electron && entry != *current && holds_electron(&path);
        if (kept(&entry) && !replaced) || !is_own(&path, &entry) {
            continue;
        }
        let droppable = if entry.contains(".tmp-") {
            is_abandoned(&entry)
        } else if entry.contains(".invalid-") {
            age(&path) >= INVALID_KEPT
        } else {
            is_safe_version(&entry)
        };
        if !droppable || in_use(collect.runner, &path).await {
            continue;
        }
        let unchanged = read_state(collect.state_dir).is_ok_and(|latest| latest == state)
            && points_to().unwrap_or(false)
            && is_own(&path, &entry);
        if unchanged && remove(&path).is_ok() {
            removed.push(entry);
        }
    }
    removed.sort();
    Ok(removed)
}
