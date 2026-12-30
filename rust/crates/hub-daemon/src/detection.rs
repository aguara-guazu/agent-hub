//! The clients of the machine: `detectClis` of `app.ts`. A client is found by its files or, for
//! those that have not written any yet, by its executable.

use std::path::{Path, PathBuf};

use crate::adapters::{CLI_KINDS, Detection, config_path, detect, same_path};
use crate::config::System;
use crate::paths::Under;

/// Executable names of the clients that ship one.
const BINARIES: [(&str, &[&str]); 6] = [
    ("claude_code", &["claude"]),
    ("codex_cli", &["codex"]),
    ("gemini_cli", &["gemini"]),
    ("kiro", &["kiro-cli"]),
    ("opencode", &["opencode"]),
    ("antigravity", &["agy", "antigravity"]),
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Clients {
    pub found: Vec<Detection>,
    pub missing: Vec<String>,
}

fn executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).is_ok_and(|info| info.permissions().mode() & 0o111 != 0)
    }
    // On Windows the extension decides what runs.
    #[cfg(not(unix))]
    {
        path.exists()
    }
}

/// The folders where a client is looked for. `PATH` counts only for the real home.
fn directories(system: &System<'_>, home: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = [".local/bin", ".cargo/bin", ".opencode/bin"]
        .iter()
        .map(|folder| home.under(folder))
        .collect();
    if same_path(home, &system.home) {
        let path = (system.env)("PATH").unwrap_or_default();
        found.extend(std::env::split_paths(&path));
    }
    found
}

fn extensions(system: &System<'_>) -> Vec<String> {
    if !cfg!(windows) {
        return vec![String::new()];
    }
    (system.env)("PATHEXT")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into())
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_lowercase)
        .collect()
}

pub fn detect_clis(system: &System<'_>, home: &Path) -> Clients {
    let mut found: Vec<Detection> = CLI_KINDS
        .iter()
        .filter_map(|kind| detect(system, kind, home))
        .collect();
    let directories = directories(system, home);
    let extensions = extensions(system);
    for (kind, names) in BINARIES {
        if found.iter().any(|client| client.cli_kind == kind) {
            continue;
        }
        let candidates = directories.iter().flat_map(|directory| {
            names
                .iter()
                .map(move |name| directory.join(name).into_os_string())
        });
        let evidence = candidates
            .flat_map(|base| {
                extensions.iter().map(move |extension| {
                    let mut path = base.clone();
                    path.push(extension);
                    PathBuf::from(path)
                })
            })
            .find(|path| executable(path));
        if let Some(evidence) = evidence {
            found.push(Detection {
                cli_kind: kind.to_owned(),
                home: home.to_path_buf(),
                config_path: config_path(system, kind, home),
                evidence,
            });
        }
    }
    let missing = CLI_KINDS
        .iter()
        .filter(|kind| !found.iter().any(|client| client.cli_kind == **kind))
        .map(|kind| (*kind).to_owned())
        .collect();
    Clients { found, missing }
}
