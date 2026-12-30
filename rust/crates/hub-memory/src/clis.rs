//! The agent CLIs that can read a source for the memory, and where each one is installed.

use std::env;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cli {
    ClaudeCode,
    Codex,
    Kiro,
}

impl Cli {
    pub const ALL: [Self; 3] = [Self::ClaudeCode, Self::Codex, Self::Kiro];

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

    /// Looks in `PATH` and where the installers leave it. Nothing is run.
    pub fn find(self, home: &Path) -> Option<PathBuf> {
        let path = env::var_os("PATH").unwrap_or_default();
        let mut folders: Vec<PathBuf> = env::split_paths(&path)
            .filter(|folder| !folder.as_os_str().is_empty())
            .collect();
        folders.extend([".local/bin", ".bun/bin", ".volta/bin"].map(|folder| home.join(folder)));
        if !cfg!(windows) {
            folders.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
        }
        folders.extend(env::var_os("APPDATA").map(|folder| Path::new(&folder).join("npm")));
        let versions = std::fs::read_dir(home.join(".nvm/versions/node"));
        let mut versions: Vec<PathBuf> = versions
            .into_iter()
            .flatten()
            .flatten()
            .map(|version| version.path().join("bin"))
            .collect();
        versions.sort();
        folders.extend(versions);
        folders
            .iter()
            .flat_map(|folder| self.candidates(folder))
            .find(|path| is_program(path))
    }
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
