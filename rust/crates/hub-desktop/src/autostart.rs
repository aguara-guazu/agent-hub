//! `autostart.ts`: start of the app when the person logs in.
//!
//! macOS and Windows go through the login item of the system, behind a trait; Linux has no API and
//! gets a `.desktop` file under `autostart`.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{Error, Log};

pub trait LoginItem: Send + Sync {
    fn open_at_login(&self) -> Result<bool, Error>;
    fn set_open_at_login(&self, enabled: bool) -> Result<(), Error>;
}

pub enum Target {
    Linux {
        /// `XDG_CONFIG_HOME`, or `.config` in the home.
        config_home: PathBuf,
        app_name: String,
        /// The stable file: of an AppImage, the image and not where it is mounted.
        executable: PathBuf,
    },
    Native(Arc<dyn LoginItem>),
}

pub struct Autostart {
    target: Target,
    /// An instance with its own data is not the installation of the person: it registers nothing.
    isolated: bool,
    skipped: AtomicBool,
    log: Log,
}

pub fn linux_path(config_home: &Path) -> PathBuf {
    config_home.join("autostart").join("agent-hub.desktop")
}

pub fn linux_entry(app_name: &str, executable: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName={app_name}\nExec={} --hidden\n\
         X-GNOME-Autostart-enabled=true\nTerminal=false\n",
        executable.display()
    )
}

impl Autostart {
    pub fn new(target: Target, isolated: bool, log: Log) -> Self {
        Self {
            target,
            isolated,
            skipped: AtomicBool::new(false),
            log,
        }
    }

    pub fn is_enabled(&self) -> Result<bool, Error> {
        match &self.target {
            Target::Linux { config_home, .. } => Ok(linux_path(config_home).exists()),
            Target::Native(item) => item.open_at_login(),
        }
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<(), Error> {
        if self.isolated {
            if !self.skipped.swap(true, Ordering::Relaxed) {
                (self.log)(
                    "[autostart] instancia aislada (AGENTHUB_DESKTOP_STATE_DIR): no se registran \
                     ítems de inicio de sesión",
                );
            }
            return Ok(());
        }
        match &self.target {
            Target::Linux {
                config_home,
                app_name,
                executable,
            } => {
                let path = linux_path(config_home);
                if enabled {
                    write_entry(&path, &linux_entry(app_name, executable))?;
                } else if path.exists() {
                    fs::remove_file(path)?;
                }
                Ok(())
            }
            Target::Native(item) => item.set_open_at_login(enabled),
        }
    }
}

fn write_entry(path: &Path, contents: &str) -> Result<(), Error> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o644);
    options.open(path)?.write_all(contents.as_bytes())?;
    Ok(())
}
