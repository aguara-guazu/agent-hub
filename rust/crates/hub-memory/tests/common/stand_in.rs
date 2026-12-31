//! Programs that only pretend to be others, and the environment of whoever starts them.
#![allow(dead_code, clippy::unwrap_used)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Where the folders of the person have this program.
pub fn found(program: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    let name = file(program);
    let mut files = std::env::split_paths(&path).map(|folder| folder.join(&name));
    files.find(|file| file.is_file()).unwrap()
}

/// The name of the file of a program.
pub fn file(program: &str) -> String {
    format!("{program}{}", std::env::consts::EXE_SUFFIX)
}

/// `name` in the folder runs the script with its own name first.
pub fn stand_in(folder: &Path, name: &str, script: &Path) -> PathBuf {
    runs(&folder.join(name), &[script.to_str().unwrap(), name])
}

/// The program that runs `node` with these words before its own. Windows looks for some programs
/// only as `.exe` and does not start a script by itself.
#[cfg(windows)]
pub fn runs(file: &Path, words: &[&str]) -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    const SOURCE: &str = r#"
        fn main() {
            let program = std::env::current_exe().unwrap();
            let words = std::fs::read_to_string(program.with_extension("words")).unwrap();
            let mut words = words.lines();
            let mut command = std::process::Command::new(words.next().unwrap());
            command.args(words).args(std::env::args_os().skip(1));
            std::process::exit(command.status().unwrap().code().unwrap_or(1));
        }
    "#;
    let built = BUILT.get_or_init(|| {
        let folder = std::env::temp_dir().join(format!("hub-stand-in-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (source, program) = (folder.join("main.rs"), folder.join("main.exe"));
        std::fs::write(&source, SOURCE).unwrap();
        let mut rustc = std::process::Command::new("rustc");
        rustc
            .args(["--edition", "2024", "-o"])
            .arg(&program)
            .arg(&source);
        let told = rustc.output().unwrap();
        assert!(told.status.success(), "{told:?}");
        program
    });
    let node = found("node");
    let words = [&[node.to_str().unwrap()], words].concat().join("\n");
    std::fs::write(file.with_extension("words"), words).unwrap();
    let program = file.with_extension("exe");
    std::fs::copy(built, &program).unwrap();
    program
}

/// The program that runs `node` with these words before its own.
#[cfg(unix)]
pub fn runs(file: &Path, words: &[&str]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let words = words.join("' '");
    let text = format!(
        "#!/bin/sh\nexec '{}' '{words}' \"$@\"\n",
        found("node").display()
    );
    std::fs::write(file, text).unwrap();
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
    file.to_owned()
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
        // Without what it knows of them, PowerShell reads every module of the computer.
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let modules = system.join("WindowsPowerShell\\v1.0\\Modules");
        given.push(("PSModulePath".into(), modules.into()));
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

/// What is known of the process that noted its number at this instant, while it runs.
#[cfg(unix)]
pub fn still(process: &str, _: i64) -> Option<String> {
    is_alive(process).then(|| process.to_owned())
}

/// Windows gives the number of a process that is gone to another one soon after.
#[cfg(windows)]
pub fn still(process: &str, noted: i64) -> Option<String> {
    if !is_alive(process) {
        return None;
    }
    let asked = format!(
        "$p = Get-CimInstance Win32_Process -Filter 'ProcessId = {process}'; if ($p) {{ \
         $at = [DateTimeOffset]$p.CreationDate; \
         \"$($at.ToUnixTimeMilliseconds()) $($p.ParentProcessId) $($p.CommandLine)\" }}"
    );
    let told = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &asked])
        .output()
        .unwrap();
    let told = String::from_utf8_lossy(&told.stdout).trim().to_owned();
    let (began, _) = told.split_once(' ')?;
    (began.parse::<i64>().unwrap() <= noted).then(|| format!("{process}: {told}"))
}
