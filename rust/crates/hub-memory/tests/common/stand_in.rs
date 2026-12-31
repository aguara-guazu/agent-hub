//! Programs that only pretend to be others, and the environment of whoever starts them.
#![allow(dead_code, clippy::unwrap_used)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Where the folders of the person have this program.
pub fn found(program: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    let name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    let mut files = std::env::split_paths(&path).map(|folder| folder.join(&name));
    files.find(|file| file.is_file()).unwrap()
}

/// `name` in the folder runs the script with its own name first.
pub fn stand_in(folder: &Path, name: &str, script: &Path) {
    let (node, script) = (found("node"), script.display());
    let node = node.display();
    #[cfg(windows)]
    {
        let text = format!("@\"{node}\" \"{script}\" {name} %*\r\n");
        std::fs::write(folder.join(name).with_extension("cmd"), text).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let file = folder.join(name);
        let text = format!("#!/bin/sh\nexec '{node}' '{script}' {name} \"$@\"\n");
        std::fs::write(&file, text).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The programs of the folder and those of the system.
pub fn search_path(folder: &Path) -> OsString {
    let mut folders = vec![folder.to_owned()];
    #[cfg(unix)]
    folders.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
    #[cfg(windows)]
    {
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        folders.push(found("git").parent().unwrap().to_owned());
        folders.push(system.join("WindowsPowerShell\\v1.0"));
        folders.push(system);
    }
    std::env::join_paths(folders).unwrap()
}

/// What a program needs to start with an environment of its own.
pub fn of_the_system(home: &Path, temporary: &Path) -> Vec<(OsString, OsString)> {
    let mut given: Vec<(OsString, OsString)> = vec![
        ("HOME".into(), home.into()),
        ("TMPDIR".into(), temporary.into()),
    ];
    if cfg!(windows) {
        for name in ["SystemRoot", "ComSpec", "PATHEXT", "SystemDrive", "windir"] {
            given.extend(std::env::var_os(name).map(|value| (name.into(), value)));
        }
        given.push(("USERPROFILE".into(), home.into()));
        given.push(("APPDATA".into(), home.join("AppData\\Roaming").into()));
        given.push(("LOCALAPPDATA".into(), home.join("AppData\\Local").into()));
        for name in ["TEMP", "TMP"] {
            given.push((name.into(), temporary.into()));
        }
    }
    given
}

pub fn is_alive(process: &str) -> bool {
    let told = if cfg!(windows) {
        let only = format!("PID eq {process}");
        std::process::Command::new("tasklist")
            .args(["/NH", "/FI", &only])
            .output()
    } else {
        std::process::Command::new("/bin/kill")
            .args(["-0", process])
            .output()
    };
    let told = told.unwrap();
    told.status.success() && (cfg!(unix) || String::from_utf8_lossy(&told.stdout).contains(process))
}
