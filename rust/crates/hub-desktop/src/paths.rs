//! `paths.ts`: where the parts of an installed app are.
//!
//! The layout under `app/` is the one of 1.0.x, which the launcher of the gateway and the client
//! configurations depend on. The core and the daemon are now programs next to the one of the app.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub struct Paths {
    pub core_command: PathBuf,
    pub daemon_command: PathBuf,
    pub daemon_args: Vec<OsString>,
    /// Folder that the core serves as the console.
    pub console: PathBuf,
    /// The file that the launcher of the gateway asks for.
    pub entry: PathBuf,
    pub icon: PathBuf,
    /// The native libraries of the local models.
    pub libraries: PathBuf,
}

/// `binaries` is the folder of the program of the app and `resources` the one of its resources;
/// `system` is `std::env::consts::OS`.
pub fn resolve(binaries: &Path, resources: &Path, system: &str) -> Paths {
    let suffix = if system == "windows" { ".exe" } else { "" };
    let app = resources.join("app");
    let icon = match system {
        "windows" => "icon.ico",
        "macos" => "icon.icns",
        _ => "icon.png",
    };
    Paths {
        core_command: binaries.join(format!("agenthub-core{suffix}")),
        daemon_command: binaries.join(format!("agenthub-daemon{suffix}")),
        daemon_args: ["run", "--local"].map(OsString::from).to_vec(),
        console: app.join("frontend").join("dist"),
        entry: app.join("desktop").join("dist").join("entry.js"),
        icon: app.join("desktop").join("assets").join(icon),
        libraries: resources.join("lib"),
    }
}
