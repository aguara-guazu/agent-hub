//! The programs that can read a source for the memory, and where each one is installed.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cli {
    ClaudeCode,
    Codex,
    Kiro,
}

impl Cli {
    pub const ALL: [Self; 3] = [Self::ClaudeCode, Self::Codex, Self::Kiro];

    /// By the name it has in the settings.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cli| cli.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex_cli",
            Self::Kiro => "kiro",
        }
    }

    /// Under `folder`: its executable and the entry of its npm package.
    fn candidates(self, folder: &Path) -> Vec<PathBuf> {
        let (binary, package) = match self {
            Self::ClaudeCode => ("claude", Some("@anthropic-ai/claude-code/cli.js")),
            Self::Codex => ("codex", Some("@openai/codex/bin/codex.js")),
            Self::Kiro => ("kiro-cli", None),
        };
        let mut paths = vec![folder.join(format!("{binary}{}", env::consts::EXE_SUFFIX))];
        let modules = folder.join("node_modules");
        // What the `claude.cmd` of npm runs, without its shell.
        if cfg!(windows) && self == Self::ClaudeCode {
            paths.push(modules.join("@anthropic-ai/claude-code/bin/claude.exe"));
        }
        paths.extend(package.map(|package| modules.join(package)));
        paths
    }
}

/// Where the programs of this computer can be. Nothing is run to find them.
#[derive(Clone, Debug, Default)]
pub struct Programs {
    pub home: PathBuf,
    /// The `PATH`, `APPDATA` and `LOCALAPPDATA` variables.
    pub path: OsString,
    pub app_data: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
}

impl Programs {
    pub fn here(home: &Path) -> Self {
        let folder = |name: &str| {
            let value = env::var_os(name).filter(|value| !value.is_empty());
            value.map(PathBuf::from)
        };
        Self {
            home: home.to_owned(),
            path: env::var_os("PATH").unwrap_or_default(),
            app_data: folder("APPDATA"),
            local_app_data: folder("LOCALAPPDATA"),
        }
    }

    pub fn cli(&self, cli: Cli) -> Option<PathBuf> {
        let mut folders = self.folders(&[".local/bin", ".bun/bin", ".volta/bin"]);
        folders.extend(self.npm());
        folders.extend(self.node_versions());
        first(&folders, |folder| cli.candidates(folder))
    }

    pub fn opencode(&self) -> Option<PathBuf> {
        let mut folders = self.folders(&[".opencode/bin", ".local/bin", ".bun/bin"]);
        folders.extend(self.npm());
        folders.push(self.home.join("scoop/apps/opencode/current"));
        folders.extend(self.node_versions());
        first(&folders, |folder| {
            let mut paths = vec![folder.join(format!("opencode{}", env::consts::EXE_SUFFIX))];
            if cfg!(windows) {
                // Windows on ARM also runs the x64 build, when it is the one npm installed.
                let builds: &[&str] = match env::consts::ARCH {
                    "aarch64" => &["arm64", "x64"],
                    _ => &["x64"],
                };
                for modules in ["node_modules", "node_modules/opencode-ai/node_modules"] {
                    paths.extend(builds.iter().map(|build| {
                        let program = format!("opencode-windows-{build}/bin/opencode.exe");
                        folder.join(modules).join(program)
                    }));
                }
            }
            paths
        })
    }

    pub fn ollama(&self) -> Option<PathBuf> {
        let mut folders = self.folders(&[".local/bin"]);
        if !cfg!(windows) {
            folders.push("/Applications/Ollama.app/Contents/Resources".into());
        }
        let local = self.local_app_data.as_ref();
        folders.extend(local.map(|root| root.join("Programs").join("Ollama")));
        let name = format!("ollama{}", env::consts::EXE_SUFFIX);
        first(&folders, |folder| vec![folder.join(&name)])
    }

    /// The engine the memory starts with: one the person already has, or else the one that only
    /// needs a key.
    pub fn preferred_engine(&self) -> &'static str {
        if self.cli(Cli::ClaudeCode).is_some() {
            "claude_code"
        } else if self.cli(Cli::Codex).is_some() {
            "codex_cli"
        } else if self.opencode().is_some() {
            "opencode"
        } else if self.cli(Cli::Kiro).is_some() {
            "kiro"
        } else if self.ollama().is_some() {
            "ollama"
        } else {
            "deepseek"
        }
    }

    /// `PATH`, `own` under the home of the person and the ones of Homebrew.
    fn folders(&self, own: &[&str]) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = env::split_paths(&self.path)
            .filter(|folder| !folder.as_os_str().is_empty())
            .collect();
        folders.extend(own.iter().map(|folder| self.home.join(folder)));
        if !cfg!(windows) {
            folders.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
        }
        folders
    }

    fn npm(&self) -> Option<PathBuf> {
        Some(self.app_data.as_ref()?.join("npm"))
    }

    /// The ones nvm keeps.
    fn node_versions(&self) -> Vec<PathBuf> {
        let versions = std::fs::read_dir(self.home.join(".nvm/versions/node"));
        let versions = versions.into_iter().flatten().flatten();
        let mut versions: Vec<PathBuf> = versions.map(|entry| entry.path().join("bin")).collect();
        versions.sort();
        versions
    }
}

fn first(folders: &[PathBuf], candidates: impl Fn(&Path) -> Vec<PathBuf>) -> Option<PathBuf> {
    let mut found = folders.iter().flat_map(|folder| candidates(folder));
    found.find(|path| is_program(path))
}

/// A script only has to be readable, and a program executable.
fn is_program(path: &Path) -> bool {
    let Ok(entry) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    let runs = std::os::unix::fs::PermissionsExt::mode(&entry.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let runs = true;
    entry.is_file() && (runs || path.extension().is_some_and(|extension| extension == "js"))
}
