//! What the app knows of its process, its files and the computer before it opens.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hub_desktop::autostart::{Autostart, Target};
use hub_desktop::lifecycle::Launch;
use hub_desktop::paths::{self, Paths};
use hub_desktop::{Clock, Log};

pub const APP_NAME: &str = "Agent Hub";

/// Without the image of another program, whose terminal opened this one.
pub fn variable(name: &str) -> Option<String> {
    let value = match name {
        "APPIMAGE" => hub_desktop::appimage::image(),
        _ => std::env::var_os(name),
    }?;
    Some(value.to_string_lossy().into_owned())
}

fn folder(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name).filter(|value| !value.is_empty())?;
    Some(value.into())
}

pub fn clock() -> Clock {
    std::sync::Arc::new(now)
}

pub fn now() -> i64 {
    let gone = SystemTime::now().duration_since(UNIX_EPOCH);
    gone.map_or(0, |gone| {
        i64::try_from(gone.as_millis()).unwrap_or(i64::MAX)
    })
}

pub struct Facts {
    pub arguments: Vec<String>,
    pub executable: PathBuf,
    pub home: PathBuf,
    /// `userData` of Electron, or the one of `AGENTHUB_DESKTOP_STATE_DIR`.
    pub state_dir: PathBuf,
    /// With data of its own it is not the installation of the person.
    pub isolated: bool,
    pub packaged: bool,
    pub started: f64,
    resources: PathBuf,
}

/// The folder of an instance that is not the installation of the person.
pub fn own_data() -> Option<PathBuf> {
    folder("AGENTHUB_DESKTOP_STATE_DIR")
}

/// `app.getPath("appData")`.
fn application_data(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else if cfg!(windows) {
        folder("APPDATA").unwrap_or_else(|| home.join("AppData").join("Roaming"))
    } else {
        folder("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))
    }
}

impl Facts {
    pub fn read(arguments: Vec<String>) -> std::io::Result<Self> {
        #[allow(clippy::cast_precision_loss)]
        let started = now() as f64;
        let executable = std::env::current_exe()?;
        let home = std::env::home_dir().unwrap_or_default();
        let own = own_data();
        let binaries = executable.parent().unwrap_or(Path::new("")).to_owned();
        let resources = if cfg!(target_os = "macos") {
            binaries.with_file_name("Resources")
        } else {
            // An AppImage has the usual folders of Linux inside.
            let beside = binaries.join("resources");
            let shared = binaries.join("../lib").join(APP_NAME);
            if cfg!(target_os = "linux") && !beside.is_dir() {
                shared
            } else {
                beside
            }
        };
        Ok(Self {
            arguments,
            state_dir: own
                .clone()
                .unwrap_or_else(|| application_data(&home).join(APP_NAME)),
            isolated: own.is_some(),
            packaged: cfg!(not(debug_assertions)),
            home,
            executable,
            started,
            resources,
        })
    }

    /// What installs WebView2, which the package brings.
    #[cfg(windows)]
    pub fn webview_setup(&self) -> PathBuf {
        self.resources.join("MicrosoftEdgeWebview2Setup.exe")
    }

    /// The memory of the core.
    pub fn memory_dir(&self) -> PathBuf {
        folder("AGENTHUB_MEMORY_DIR").unwrap_or_else(|| self.state_dir.join("memory"))
    }

    pub fn argument(&self, name: &str) -> bool {
        self.arguments.iter().any(|argument| argument == name)
    }

    /// Apps started by the system get a short `PATH`: the usual folders of the clients go after it.
    /// On Windows the ones of Unix would be folders that any account may create.
    pub fn path_variable(&self) -> Option<OsString> {
        let current = std::env::var_os("PATH").unwrap_or_default();
        let mut folders: Vec<PathBuf> = std::env::split_paths(&current)
            .filter(|folder| !folder.as_os_str().is_empty())
            .collect();
        let mut usual = vec![self.home.join(".local/bin"), self.home.join(".cargo/bin")];
        if cfg!(unix) {
            usual.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
        }
        for folder in usual {
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
        std::env::join_paths(folders).ok()
    }

    fn paths(&self) -> Paths {
        let binaries = self.executable.parent().unwrap_or(Path::new(""));
        let mut found = paths::resolve(binaries, &self.resources, std::env::consts::OS);
        if !self.packaged {
            // The programs are built together, and the rest is where the repository has it.
            let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
            found.console = repository.join("frontend").join("dist");
            found.entry = repository.join("desktop/dist/entry.js");
            let icon = found.icon.file_name().unwrap_or_default().to_owned();
            found.icon = repository.join("desktop/assets").join(icon);
            found.libraries = folder("AGENTHUB_MODEL_LIBRARIES").unwrap_or(found.libraries);
        }
        found
    }

    /// The program that runs the local models, and their native libraries.
    pub fn models(&self) -> (PathBuf, PathBuf) {
        let paths = self.paths();
        let name = format!("agenthub-infer{}", std::env::consts::EXE_SUFFIX);
        (paths.core_command.with_file_name(name), paths.libraries)
    }

    pub fn launch(&self, version: String) -> Launch {
        let paths = self.paths();
        Launch {
            state_dir: self.state_dir.clone(),
            home: self.home.clone(),
            account_home: crate::system::account_home().unwrap_or_else(|| self.home.clone()),
            executable: self.executable.clone(),
            version,
            packaged: self.packaged,
            arguments: self.arguments.clone(),
            variables: std::sync::Arc::new(variable),
            trust: paths.entry.with_file_name("update-trust.json"),
            paths,
            arch: match std::env::consts::ARCH {
                "aarch64" => "arm64".to_owned(),
                "x86_64" => "x64".to_owned(),
                other => other.to_owned(),
            },
            release: hub_gateway::platform::release(),
            started: self.started,
        }
    }

    /// What is opened to start the app.
    pub fn opened(&self) -> PathBuf {
        let image = hub_desktop::appimage::image();
        image.map_or_else(|| self.executable.clone(), PathBuf::from)
    }

    pub fn autostart(&self, log: Log) -> Autostart {
        #[cfg(target_os = "macos")]
        let target = Target::Native(std::sync::Arc::new(hub_desktop::login_item::MainApp));
        #[cfg(windows)]
        let target = Target::Native(std::sync::Arc::new(hub_desktop::login_item::RunKey {
            executable: self.executable.to_string_lossy().into_owned(),
        }));
        #[cfg(not(any(target_os = "macos", windows)))]
        let target = Target::Linux {
            config_home: application_data(&self.home),
            app_name: APP_NAME.to_owned(),
            executable: self.opened(),
        };
        // A build that is not installed would leave an entry to a file that goes away.
        Autostart::new(target, self.isolated || !self.packaged, log)
    }
}
