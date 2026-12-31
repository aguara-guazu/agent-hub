//! `updater.ts`: the check of the releases, the verified download and the installation of each
//! platform. On macOS it only prepares a verified bundle beside the installed one; the watchdog
//! swaps them.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::contract::{Artifact, TrustAuth, TrustSet, incoming_path, is_hex64};
use super::feed::{self, Feed, Release, ReleaseAsset, published_digest};
use super::journal::{self, sha256_file};
use super::store::{Store, compare_versions};
use super::text::{Language, Message};
use super::trust::{Rejected, verify_manifest};
use crate::command::{Failed, Runner, Spawner};
use crate::{Error, Log, lock};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// The signed manifest of a release; its signature is the same name with `.sig`.
pub const MANIFEST_NAME: &str = "AgentHub-update.json";
const COMMAND_LIMIT: Duration = Duration::from_secs(120);
const BRIDGE_SCAN_LIFE: Duration = Duration::from_secs(60 * 60);

/// A short and unique name for an update.
pub fn new_transaction_id() -> String {
    let mut time = u64::try_from(journal::now_ms()).unwrap_or(0);
    let mut digits = Vec::new();
    loop {
        let digit = u32::try_from(time % 36).unwrap_or(0);
        digits.extend(char::from_digit(digit, 36));
        time /= 36;
        if time == 0 {
            break;
        }
    }
    let mut random = [0; 4];
    // Without random bytes the time still tells the transactions of one run apart.
    let _ = getrandom::fill(&mut random);
    let random: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let time: String = digits.iter().rev().collect();
    format!("{time}-{random}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Dmg,
    Nsis,
    AppImage,
    Notify,
}

impl Strategy {
    pub fn name(self) -> &'static str {
        match self {
            Self::Dmg => "dmg",
            Self::Nsis => "nsis",
            Self::AppImage => "appimage",
            Self::Notify => "notify",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Macos,
    Windows,
    Linux,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }
}

/// The name that Node gives to the processor of this build.
pub fn current_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

/// The name of the artifact published for the platform.
pub fn asset_name(strategy: Strategy, arch: &str) -> Option<String> {
    let cpu = if arch == "arm64" { "arm64" } else { "x64" };
    match strategy {
        Strategy::Dmg => Some(format!("AgentHub-{cpu}.dmg")),
        Strategy::Nsis => Some(format!("AgentHub-Setup-{cpu}.exe")),
        Strategy::AppImage => {
            let cpu = if cpu == "x64" { "x86_64" } else { "arm64" };
            Some(format!("AgentHub-{cpu}.AppImage"))
        }
        Strategy::Notify => None,
    }
}

/// The `.app` bundle that holds the executable.
pub fn bundle_of(executable: &str) -> Option<&str> {
    executable
        .find("/Contents/MacOS/")
        .filter(|at| *at > 0)
        .map(|at| &executable[..at])
}

/// [`bundle_of`] resolved to its real path: the stage and the swap never go through links.
pub fn real_bundle_of(executable: &str) -> Option<String> {
    let bundle = bundle_of(executable)?;
    Some(fs::canonicalize(bundle).map_or_else(
        |_| bundle.to_owned(),
        |real| real.to_string_lossy().into_owned(),
    ))
}

/// How this installation can be updated; `Notify` when it can only be told.
pub fn detect_strategy(platform: Platform, executable: &str, appimage: Option<&str>) -> Strategy {
    match platform {
        Platform::Macos if bundle_of(executable).is_some() => Strategy::Dmg,
        // The installer leaves its uninstaller beside the executable; the portable zip does not.
        Platform::Windows
            if Path::new(executable)
                .parent()
                .is_some_and(|folder| folder.join("Uninstall Agent Hub.exe").exists()) =>
        {
            Strategy::Nsis
        }
        Platform::Linux if appimage.is_some_and(|path| !path.is_empty()) => Strategy::AppImage,
        _ => Strategy::Notify,
    }
}

/// The size and the SHA-256 again right before applying: the file may have changed while waiting.
pub fn revalidate_artifact(path: &Path, sha256: &str, size: u64) -> Result<(), Message> {
    if sha256.is_empty() || size == 0 {
        return Err(Message::DigestMissing);
    }
    if fs::metadata(path)?.len() != size {
        return Err(Message::Incomplete);
    }
    if sha256_file(path)? != sha256.to_lowercase() {
        return Err(Message::HashMismatch);
    }
    Ok(())
}

async fn run(runner: &dyn Runner, command: &str, args: &[&str]) -> Result<String, Failed> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    tokio::time::timeout(COMMAND_LIMIT, runner.run(command, args))
        .await
        .unwrap_or_else(|_| {
            Err(Failed {
                message: format!("Command failed: {command}\nETIMEDOUT"),
                ..Failed::default()
            })
        })
}

fn failed(error: Failed) -> Message {
    Message::Other(error.message)
}

/// The architecture as `lipo` names it.
fn macho(arch: &str) -> &str {
    if arch == "x64" { "x86_64" } else { arch }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// What the bundle of a release has to be.
#[derive(Clone, Debug)]
pub struct Expected {
    pub bundle_id: String,
    pub version: String,
    pub arch: String,
}

/// Exact identity, coherent signature and native architecture, before swapping it in.
pub async fn verify_staged_bundle(
    runner: &dyn Runner,
    staged: &Path,
    expected: &Expected,
) -> Result<(), Message> {
    let plist = path_text(&staged.join("Contents").join("Info.plist"));
    let info = run(
        runner,
        "/usr/bin/plutil",
        &["-convert", "json", "-o", "-", "--", &plist],
    )
    .await
    .map_err(failed)?;
    let info: Value = serde_json::from_str(&info).map_err(|_| Message::BundleMismatch)?;
    let property = |key: &str| info.get(key).and_then(Value::as_str);
    if property("CFBundleIdentifier") != Some(&expected.bundle_id) {
        return Err(Message::BundleMismatch);
    }
    if property("CFBundleShortVersionString") != Some(&expected.version) {
        return Err(Message::VersionMismatch);
    }
    let staged_text = path_text(staged);
    run(
        runner,
        "/usr/bin/codesign",
        &["--verify", "--deep", "--strict", &staged_text],
    )
    .await
    .map_err(|_| Message::CodesignInvalid)?;
    let executable = property("CFBundleExecutable")
        .filter(|name| !name.is_empty() && !name.contains('/'))
        .ok_or(Message::BundleMismatch)?;
    let executable = path_text(&staged.join("Contents").join("MacOS").join(executable));
    let archs = run(runner, "/usr/bin/lipo", &["-archs", &executable])
        .await
        .map_err(failed)?;
    if !archs
        .split_whitespace()
        .any(|found| found == macho(&expected.arch))
    {
        return Err(Message::ArchMismatch);
    }
    Ok(())
}

/// `fsync` of every file and folder of a tree, without following links, and of its folder.
pub fn fsync_tree(root: &Path) -> io::Result<()> {
    fn walk(folder: &Path) -> io::Result<()> {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk(&entry.path())?;
            } else if kind.is_file() {
                journal::fsync_path(&entry.path())?;
            }
        }
        journal::fsync_path(folder)
    }
    walk(root)?;
    journal::fsync_path(journal::parent(root))
}

/// `mkdtemp`: a new folder, private to the person, whose name starts with `prefix`.
fn temporary_folder(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let mut random = [0; 6];
    loop {
        getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
        let suffix: String = random
            .iter()
            .filter_map(|byte| char::from_digit(u32::from(*byte) % 36, 36))
            .collect();
        let path = parent.join(format!("{prefix}{suffix}"));
        let mut builder = fs::DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            created => return created.map(|()| path),
        }
    }
}

/// Deletions of bundles go through `/bin/rm`: a binary still mapped by a live process can leave
/// the removal of the standard library half done.
async fn remove_tree(runner: &dyn Runner, path: &str) {
    let _ = run(runner, "/bin/rm", &["-rf", path]).await;
}

/// Mounts the dmg, copies the app to `stage`, verifies it and unmounts. The installed bundle is
/// not touched: when something fails the stage is removed.
pub async fn stage_dmg(
    runner: &dyn Runner,
    temporary: &Path,
    dmg: &Path,
    stage: &Path,
    expected: &Expected,
) -> Result<(), Message> {
    let mount = temporary_folder(temporary, "agenthub-mount-")?;
    let mount_text = path_text(&mount);
    let stage_text = path_text(stage);
    let copy = async {
        let dmg = path_text(dmg);
        run(
            runner,
            "hdiutil",
            &[
                "attach",
                "-nobrowse",
                "-readonly",
                "-mountpoint",
                &mount_text,
                &dmg,
            ],
        )
        .await
        .map_err(failed)?;
        let listing = run(runner, "/bin/ls", &[&mount_text])
            .await
            .map_err(failed)?;
        let app = listing
            .lines()
            .map(str::trim)
            .find(|entry| entry.ends_with(".app"))
            .ok_or(Message::BundleMismatch)?;
        let source = path_text(&mount.join(app));
        remove_tree(runner, &stage_text).await;
        let copied = async {
            run(runner, "ditto", &[&source, &stage_text])
                .await
                .map_err(failed)?;
            let _ = run(
                runner,
                "xattr",
                &["-dr", "com.apple.quarantine", &stage_text],
            )
            .await;
            verify_staged_bundle(runner, stage, expected).await?;
            // The stage has to be durable before the journal or the swap depend on it.
            if stage.exists() {
                fsync_tree(stage)?;
            }
            Ok::<_, Message>(())
        };
        let copied = copied.await;
        if copied.is_err() {
            remove_tree(runner, &stage_text).await;
        }
        copied
    };
    let staged = copy.await;
    let _ = run(runner, "hdiutil", &["detach", &mount_text, "-force"]).await;
    let _ = fs::remove_dir_all(&mount);
    if staged.is_ok() {
        let _ = fs::remove_dir_all(journal::parent(dmg));
    }
    staged
}

#[cfg(unix)]
fn may(path: &Path, mode: libc::c_int) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` ends in a null and outlives the call, which only reads it.
    #[allow(unsafe_code)]
    let allowed = unsafe { libc::access(path.as_ptr(), mode) };
    allowed == 0
}

fn is_writable(folder: &Path) -> bool {
    #[cfg(unix)]
    return may(folder, libc::W_OK);
    #[cfg(not(unix))]
    fs::metadata(folder).is_ok_and(|found| !found.permissions().readonly())
}

/// The helper of the swap has to be there, be executable, native and coherently signed.
pub async fn verify_helper(runner: &dyn Runner, helper: &Path, arch: &str) -> Result<(), Message> {
    #[cfg(unix)]
    if !may(helper, libc::X_OK) {
        return Err(Message::HelperInvalid);
    }
    let helper = path_text(helper);
    let archs = run(runner, "/usr/bin/lipo", &["-archs", &helper])
        .await
        .map_err(|_| Message::HelperInvalid)?;
    if !archs.split_whitespace().any(|found| found == macho(arch)) {
        return Err(Message::HelperInvalid);
    }
    run(
        runner,
        "/usr/bin/codesign",
        &["--verify", "--strict", &helper],
    )
    .await
    .map_err(|_| Message::HelperInvalid)?;
    Ok(())
}

/// The installer in silent mode replaces the installation of the person and, with `--force-run`,
/// opens the app again with `--updated`. It stops whatever runs from the installation folder, so
/// it starts only once the core and the daemon are stopped.
pub fn install_nsis(spawner: &dyn Spawner, installer: &Path) -> Result<(), Message> {
    spawner
        .spawn(installer, &["--updated", "/S", "--force-run"])
        .map_err(Message::Other)
}

/// Replaces the `.AppImage` in its place, with a rename in its own folder, and opens it again.
pub fn install_appimage(
    spawner: &dyn Spawner,
    downloaded: &Path,
    appimage: &Path,
) -> Result<(), Message> {
    let mut staged = appimage.as_os_str().to_owned();
    staged.push(".incoming");
    let staged = PathBuf::from(staged);
    journal::remove(&staged)?;
    if fs::rename(downloaded, &staged).is_err() {
        // Another file system: copy and remove.
        fs::copy(downloaded, &staged)?;
        journal::remove(downloaded)?;
    }
    #[cfg(unix)]
    fs::set_permissions(&staged, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    fs::rename(&staged, appimage)?;
    spawner
        .spawn(appimage, &["--hidden", "--updated"])
        .map_err(Message::Other)
}

/// A text as a literal of `PowerShell`.
fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The bridges that other programs started with the executable of this installation. The
/// installer would close them, so without an answer the installation waits.
async fn bridge_pids(
    runner: &dyn Runner,
    executable: &str,
    system_root: Option<&str>,
) -> Option<Vec<u32>> {
    let name = executable.rsplit(['\\', '/']).next().unwrap_or(executable);
    let filter = literal(&format!("Name='{}'", name.replace('\'', "\\'")));
    let script = format!(
        "$ErrorActionPreference='Stop'; ConvertTo-Json -Compress -InputObject @(Get-CimInstance Win32_Process -Filter {filter} | Where-Object {{ $_.ProcessId -ne {} -and $_.ExecutablePath -eq {} -and $_.CommandLine -like '*--agenthub-headless*' -and $_.CommandLine -notlike '*memory-hook*' }} | Select-Object -ExpandProperty ProcessId)",
        std::process::id(),
        literal(executable),
    );
    let units: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, units);
    let root = system_root
        .filter(|root| !root.is_empty())
        .unwrap_or("C:\\Windows");
    let powershell = format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let output = run(
        runner,
        &powershell,
        &["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded],
    )
    .await
    .ok()?;
    let pids: Vec<u32> = serde_json::from_str(&output).ok()?;
    pids.iter().all(|pid| *pid > 0).then_some(pids)
}

/// The keys in force and whether the signature is mandatory.
pub trait TrustProvider: Send + Sync {
    fn current(&self) -> Result<TrustSet, Error>;
    fn require_signature(&self) -> Result<bool, Error>;
}

/// The policy of versions and the preference of the person.
pub trait Gate: Send + Sync {
    fn is_enabled(&self) -> Result<bool, Error>;
    fn allows(&self, candidate: &str, current: &str, artifact: Artifact<'_>)
    -> Result<bool, Error>;
}

impl Gate for Store {
    fn is_enabled(&self) -> Result<bool, Error> {
        Store::is_enabled(self)
    }

    fn allows(
        &self,
        candidate: &str,
        current: &str,
        artifact: Artifact<'_>,
    ) -> Result<bool, Error> {
        Store::allows(self, candidate, current, artifact)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage {
    pub id: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Downloaded {
    pub version: String,
    pub path: PathBuf,
    pub strategy: Strategy,
    pub sha256: String,
    pub size: u64,
    pub trust: TrustAuth,
    pub next_trust: Option<TrustSet>,
    pub stage: Option<Stage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Disabled,
    UpToDate { version: String },
    Available { version: String, page: String },
    Downloaded(Box<Downloaded>),
    Failed { version: String, error: String },
}

/// What a check tells while it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Advance {
    Available {
        version: String,
        page: String,
    },
    Downloading {
        version: String,
        page: String,
        received_bytes: u64,
        total_bytes: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Relaunch,
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prepared {
    Ready,
    /// Waits for the reason of this code.
    Postponed(&'static str),
}

/// How many bridges an installation would close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bridges {
    Count(usize),
    Unknown,
}

pub struct Options {
    pub current_version: String,
    pub platform: Platform,
    pub arch: String,
    pub executable: String,
    /// `APPIMAGE`.
    pub appimage: Option<String>,
    /// `AGENTHUB_NO_AUTO_UPDATE=1`.
    pub no_auto_update: bool,
    /// `SystemRoot`.
    pub system_root: Option<String>,
    /// The bundle identifier that the app of the dmg has to carry.
    pub bundle_id: String,
    /// `false` outside the packaged app: it never updates itself in development.
    pub enabled: bool,
    pub repo: Option<String>,
    pub api_base: Option<String>,
    pub temporary: PathBuf,
    /// Smaller than the real one only in tests.
    pub min_asset_bytes: u64,
    pub download_timeout: Duration,
    pub idle_timeout: Duration,
    /// `agenthub-swap`; without it nothing is applied on macOS.
    pub swap_helper: PathBuf,
    pub trust: Option<Arc<dyn TrustProvider>>,
    pub gate: Option<Arc<dyn Gate>>,
    pub runner: Arc<dyn Runner>,
    pub spawner: Arc<dyn Spawner>,
    /// Whether the process still exists.
    pub alive: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    pub new_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub language: Arc<dyn Fn() -> Language + Send + Sync>,
    pub on_progress: Arc<dyn Fn(&Advance) + Send + Sync>,
    pub log: Log,
}

struct Integrity {
    sha256: String,
    size: u64,
    trust: TrustAuth,
    next_trust: Option<TrustSet>,
    key_id: Option<String>,
}

pub struct AutoUpdater {
    options: Options,
    pub strategy: Strategy,
    feed: Feed,
    bridges: Mutex<(Vec<u32>, Option<tokio::time::Instant>)>,
    /// The result of the check that ran last, shared with who asked while it ran.
    checking: tokio::sync::Mutex<Option<Status>>,
    checks: AtomicU64,
}

impl AutoUpdater {
    pub fn new(options: Options) -> Self {
        let feed = feed::resolve_feed(
            options.api_base.as_deref(),
            options.repo.as_deref(),
            &options.log,
        );
        let strategy = detect_strategy(
            options.platform,
            &options.executable,
            options.appimage.as_deref(),
        );
        Self {
            options,
            strategy,
            feed,
            bridges: Mutex::new((Vec::new(), None)),
            checking: tokio::sync::Mutex::new(None),
            checks: AtomicU64::new(0),
        }
    }

    fn text(&self, message: &Message) -> String {
        message.text((self.options.language)())
    }

    /// Looks at the latest release and, when it can install itself, downloads it. A failure of the
    /// check is a status; one of the preference is an error.
    pub async fn check(&self) -> Result<Status, Error> {
        let options = &self.options;
        if !options.enabled
            || options.no_auto_update
            || match &options.gate {
                Some(gate) => !gate.is_enabled()?,
                None => false,
            }
        {
            return Ok(Status::Disabled);
        }
        let seen = self.checks.load(Ordering::Acquire);
        let mut last = self.checking.lock().await;
        if self.checks.load(Ordering::Acquire) != seen
            && let Some(status) = last.clone()
        {
            return Ok(status);
        }
        let status = self
            .check_once()
            .await
            .unwrap_or_else(|message| Status::Failed {
                version: options.current_version.clone(),
                error: self.text(&message),
            });
        *last = Some(status.clone());
        self.checks.fetch_add(1, Ordering::Release);
        Ok(status)
    }

    fn allows(&self, version: &str, artifact: Artifact<'_>) -> Result<bool, Message> {
        let Some(gate) = &self.options.gate else {
            return Ok(true);
        };
        gate.allows(version, &self.options.current_version, artifact)
            .map_err(|error| Message::Other(error.to_string()))
    }

    async fn check_once(&self) -> Result<Status, Message> {
        let options = &self.options;
        let current = &options.current_version;
        let up_to_date = Status::UpToDate {
            version: current.clone(),
        };
        let Some(release) = feed::fetch_latest_release(&self.feed).await? else {
            return Ok(up_to_date);
        };
        let order = compare_versions(&release.version, current)
            .ok_or_else(|| Message::VersionInvalid(current.chars().take(40).collect()))?;
        if order != std::cmp::Ordering::Greater {
            return Ok(up_to_date);
        }
        let version = release.version.clone();
        // Never below the highest version installed, nor again one that failed.
        if !self.allows(&version, Artifact::Unresolved)? {
            (options.log)(&format!(
                "[updater] v{version}: omitida (ya instalada antes o marcada como fallida)"
            ));
            return Ok(up_to_date);
        }
        let page = release.page.clone();
        (options.on_progress)(&Advance::Available {
            version: version.clone(),
            page: page.clone(),
        });
        let available = Status::Available {
            version: version.clone(),
            page,
        };
        let name = asset_name(self.strategy, &options.arch);
        let asset = name.and_then(|name| release.assets.iter().find(|asset| asset.name == name));
        let Some(asset) = asset.filter(|_| self.can_write_install()) else {
            return Ok(available);
        };
        // Without a valid helper there is no point in downloading nor preparing anything.
        if self.strategy == Strategy::Dmg
            && let Err(message) = self.helper().await
        {
            (options.log)(&format!(
                "[updater] v{version}: no se descarga, el helper de intercambio no es válido ({})",
                self.text(&message)
            ));
            return Ok(available);
        }
        match self.download(&release, asset, up_to_date).await {
            Ok(status) => Ok(status),
            Err(message) => Ok(Status::Failed {
                version,
                error: self.text(&message),
            }),
        }
    }

    async fn helper(&self) -> Result<(), Message> {
        let options = &self.options;
        verify_helper(options.runner.as_ref(), &options.swap_helper, &options.arch).await
    }

    async fn download(
        &self,
        release: &Release,
        asset: &ReleaseAsset,
        up_to_date: Status,
    ) -> Result<Status, Message> {
        let options = &self.options;
        let version = &release.version;
        let integrity = self.integrity(release, asset).await?;
        if !self.allows(version, Artifact::Digest(&integrity.sha256))? {
            (options.log)(&format!(
                "[updater] v{version}: omitida (lista negra de ese artefacto)"
            ));
            return Ok(up_to_date);
        }
        let folder = temporary_folder(&options.temporary, "agenthub-update-")?;
        // The names of the assets are fixed: none has a folder in it.
        let target = folder.join(&asset.name);
        (options.log)(&format!("[updater] bajando {} (v{version})", asset.name));
        let advance = |received_bytes, total_bytes| {
            (options.on_progress)(&Advance::Downloading {
                version: version.clone(),
                page: release.page.clone(),
                received_bytes,
                total_bytes,
            });
        };
        advance(0, None);
        let digest = format!("sha256:{}", integrity.sha256);
        let feed = &self.feed;
        let downloaded = feed::download_asset(feed::Download {
            url: &asset.url,
            target: &target,
            expected_bytes: Some(integrity.size),
            digest: Some(&digest),
            min_bytes: options.min_asset_bytes,
            timeout: options.download_timeout,
            idle_timeout: options.idle_timeout,
            allow: &|url| feed::is_trusted_download(url, feed),
            progress: &|found| advance(found.received_bytes, found.total_bytes),
        })
        .await;
        if let Err(message) = downloaded {
            let _ = fs::remove_dir_all(&folder);
            return Err(message);
        }
        (options.log)(&match &integrity.key_id {
            Some(key) if integrity.trust == TrustAuth::PublisherAuthenticated => {
                format!("[updater] v{version}: publicador autenticado (clave {key})")
            }
            _ => format!("[updater] v{version}: integridad sin autenticación del publicador"),
        });
        Ok(Status::Downloaded(Box::new(Downloaded {
            version: version.clone(),
            path: target,
            strategy: self.strategy,
            sha256: integrity.sha256,
            size: integrity.size,
            trust: integrity.trust,
            next_trust: integrity.next_trust,
            stage: None,
        })))
    }

    /// SHA-256, size and authenticity of the artifact. Without SHA-256 nothing is applied. With
    /// keys in force, or the signature already required, only the signed manifest counts.
    async fn integrity(
        &self,
        release: &Release,
        asset: &ReleaseAsset,
    ) -> Result<Integrity, Message> {
        let state = |error: Error| Message::Other(error.to_string());
        let (trust, required) = match &self.options.trust {
            Some(provider) => (
                provider.current().map_err(state)?,
                provider.require_signature().map_err(state)?,
            ),
            None => (TrustSet::default(), false),
        };
        let required = required || !trust.keys.is_empty();
        let named = |name: &str| release.assets.iter().find(|asset| asset.name == name);
        let manifest = named(MANIFEST_NAME);
        let signature = named(&format!("{MANIFEST_NAME}.sig"));
        let allow = |url: &reqwest::Url| feed::is_trusted_download(url, &self.feed);
        let mut verified = None;
        if required || manifest.is_some() {
            let manifest = manifest
                .filter(|_| !required || signature.is_some())
                .ok_or(Message::ManifestMissing)?;
            let raw = feed::fetch_small(&manifest.url, &allow).await?;
            let signature = match signature {
                Some(signature) => Some(feed::fetch_small(&signature.url, &allow).await?),
                None => None,
            };
            let found = verify_manifest(&raw, signature.as_deref(), &trust, required).map_err(
                |rejected| match rejected {
                    Rejected::Manifest => Message::ManifestInvalid,
                    Rejected::Signature => Message::SignatureInvalid,
                },
            )?;
            // The tag and the manifest have to be the same text, not only the same number.
            if found.manifest.version != release.version {
                return Err(Message::ManifestInvalid);
            }
            verified = Some(found);
        }
        let entry = verified.as_ref().and_then(|found| {
            let mut assets = found.manifest.assets.iter();
            assets.find(|entry| entry.name == asset.name)
        });
        if verified.is_some() && entry.is_none() {
            return Err(Message::ManifestMissing);
        }
        let published = asset.digest.as_deref().and_then(published_digest);
        if let (Some(entry), Some(published)) = (entry, &published)
            && entry.sha256 != *published
        {
            return Err(Message::HashMismatch);
        }
        #[allow(clippy::cast_precision_loss)]
        if let (Some(entry), Some(size)) = (entry, asset.size)
            && entry.size as f64 != size
        {
            return Err(Message::Incomplete);
        }
        let sha256 = entry
            .map(|entry| entry.sha256.clone())
            .or(published)
            .filter(|digest| is_hex64(digest))
            .ok_or(Message::DigestMissing)?;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let size = entry
            .map(|entry| entry.size)
            .or_else(|| {
                asset
                    .size
                    .filter(|size| {
                        size.fract() == 0.0 && *size > 0.0 && *size <= 9_007_199_254_740_991.0
                    })
                    .map(|size| size as u64)
            })
            .filter(|size| *size > 0)
            .ok_or(Message::SizeMissing)?;
        let found_trust = verified
            .as_ref()
            .map_or(TrustAuth::IntegrityOnly, |found| found.trust);
        Ok(Integrity {
            sha256,
            size,
            trust: found_trust,
            next_trust: verified
                .as_ref()
                .and_then(|found| found.manifest.next_trust.clone()),
            key_id: verified.and_then(|found| found.key_id),
        })
    }

    /// On macOS, readies what is needed before asking for the drain, since copying and verifying a
    /// bundle takes longer than the gateways wait. It does nothing twice.
    pub async fn prepare(&self, update: &mut Downloaded) -> Result<Prepared, Error> {
        if update.strategy != Strategy::Dmg || update.stage.is_some() {
            return Ok(Prepared::Ready);
        }
        if self.helper().await.is_err() {
            return Ok(Prepared::Postponed("swap_helper_unavailable"));
        }
        let options = &self.options;
        let bundle = real_bundle_of(&options.executable)
            .ok_or_else(|| Error::Update("la app no corre desde un bundle .app".to_owned()))?;
        let worded = |message: Message| Error::Update(self.text(&message));
        revalidate_artifact(&update.path, &update.sha256, update.size).map_err(worded)?;
        let id = (options.new_id)();
        let path = PathBuf::from(incoming_path(&bundle, &id));
        let expected = Expected {
            bundle_id: options.bundle_id.clone(),
            version: update.version.clone(),
            arch: options.arch.clone(),
        };
        stage_dmg(
            options.runner.as_ref(),
            &options.temporary,
            &update.path,
            &path,
            &expected,
        )
        .await
        .map_err(worded)?;
        update.path.clone_from(&path);
        update.stage = Some(Stage { id, path });
        Ok(Prepared::Ready)
    }

    /// Installs what was downloaded and says how the current process has to end.
    pub fn apply(&self, update: &Downloaded) -> Result<Outcome, Error> {
        let options = &self.options;
        let worded = |message: Message| Error::Update(self.text(&message));
        match update.strategy {
            Strategy::Dmg => {
                return Err(Error::Update(
                    "en macOS el intercambio lo hace el vigía, no la aplicación".to_owned(),
                ));
            }
            Strategy::Nsis => {
                install_nsis(options.spawner.as_ref(), &update.path).map_err(worded)?;
            }
            Strategy::AppImage | Strategy::Notify => {
                let appimage = options
                    .appimage
                    .as_deref()
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| Error::Update("falta la variable APPIMAGE".to_owned()))?;
                install_appimage(options.spawner.as_ref(), &update.path, Path::new(appimage))
                    .map_err(worded)?;
            }
        }
        Ok(Outcome::External)
    }

    /// Live bridges that the installer would close; only the Windows installer does.
    pub async fn bridges_at_risk(&self) -> Bridges {
        if self.strategy != Strategy::Nsis {
            return Bridges::Count(0);
        }
        // A remembered pid can only postpone. The processes are listed again before letting the
        // installation go, and old identities are dropped in case a pid was reused.
        {
            let mut known = lock(&self.bridges);
            if known.1.is_some_and(|at| at.elapsed() < BRIDGE_SCAN_LIFE) {
                known.0.retain(|pid| (self.options.alive)(*pid));
                if !known.0.is_empty() {
                    return Bridges::Count(known.0.len());
                }
            }
        }
        let found = bridge_pids(
            self.options.runner.as_ref(),
            &self.options.executable,
            self.options.system_root.as_deref(),
        )
        .await;
        let mut known = lock(&self.bridges);
        *known = (
            found.clone().unwrap_or_default(),
            Some(tokio::time::Instant::now()),
        );
        found.map_or(Bridges::Unknown, |pids| Bridges::Count(pids.len()))
    }

    /// At start, the downloads that a previous update left in the temporary folder. A Windows
    /// installer still running cannot be removed and waits for the next start.
    pub fn cleanup(&self) {
        let Ok(entries) = fs::read_dir(&self.options.temporary) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("agenthub-update-") {
                let _ = journal::remove(&entry.path());
            }
        }
    }

    fn can_write_install(&self) -> bool {
        let options = &self.options;
        let folder_of = |path: &str| is_writable(journal::parent(Path::new(path)));
        match self.strategy {
            Strategy::Dmg => bundle_of(&options.executable).is_some_and(folder_of),
            Strategy::AppImage => options.appimage.as_deref().is_some_and(folder_of),
            Strategy::Nsis | Strategy::Notify => true,
        }
    }
}
