//! What the core and the daemon depend on: their variables, the secrets of
//! the session and the port of the core.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_contracts::Secret;
use tokio::net::TcpListener;

use crate::supervisor::Variables;
use crate::{Error, lock, session};

pub const CORE_HOST: &str = "127.0.0.1";
pub const DEFAULT_CORE_PORT: u16 = 8765;
pub const FALLBACK_CORE_PORTS: [u16; 4] = [18765, 28765, 38765, 48765];

pub fn base_url(port: u16) -> String {
    format!("http://{CORE_HOST}:{port}")
}

/// Argument with which the app starts again on a port that it could not store.
pub const PORT_ARGUMENT: &str = "--hub-port=";

/// File with the port chosen by an earlier start: the OAuth addresses carry it.
fn port_file(state: &Path) -> PathBuf {
    state.join("hub-port")
}

/// The port of `AGENTHUB_HUB_PORT`, else the stored one, else the usual one.
pub fn core_port(state: &Path, variable: Option<&str>) -> u16 {
    let text = match variable {
        Some(text) => text.to_owned(),
        None => fs::read_to_string(port_file(state)).unwrap_or_default(),
    };
    let digits: String = text
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let port = digits.parse().ok().filter(|port| *port != 0);
    port.unwrap_or(DEFAULT_CORE_PORT)
}

pub fn random_secret() -> Result<Secret, Error> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|error| Error::Io(io::Error::other(error.to_string())))?;
    Ok(Secret::new(URL_SAFE_NO_PAD.encode(bytes)))
}

/// Makes the folder of the data. The error is what the person is told, with the path and what to
/// do about it.
pub fn prepare_state_dir(path: &Path) -> Result<(), String> {
    let made = fs::create_dir_all(path);
    // A file in its place makes `create_dir_all` fail with an error that does not say so.
    let why = match fs::metadata(path) {
        Ok(found) if found.is_dir() => return Ok(()),
        Ok(_) => "hay un archivo en su lugar".to_owned(),
        Err(error) => made.err().unwrap_or(error).to_string(),
    };
    Err(format!(
        "No se pudo preparar la carpeta de datos de Agent Hub: {} ({why}).\n\nSi en esa ruta hay \
         un archivo, movelo a otro lugar sin borrarlo. Revisá que tengas permiso de escritura en la \
         carpeta que la contiene y que quede espacio en el disco, y volvé a abrir Agent Hub.",
        path.display()
    ))
}

/// Shortest text taken as a whole secret; the ones written here have 43 characters.
const SECRET_LENGTH: usize = 32;

/// The secret of the file, created for the owner alone when it is missing or not whole. With a
/// file that cannot be read or written the secret lasts as the process does; only a regular file
/// is ever replaced.
pub fn persistent_secret(path: &Path, log: &dyn Fn(&str)) -> Result<Secret, Error> {
    let stored = match fs::metadata(path) {
        Ok(info) if info.is_file() => fs::read(path).map(Some),
        Ok(_) => Err(io::ErrorKind::IsADirectory.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    if let Ok(Some(bytes)) = &stored
        && let Ok(text) = std::str::from_utf8(bytes)
        && text.trim().len() >= SECRET_LENGTH
        && !text.trim().contains(char::is_control)
    {
        return Ok(Secret::new(text.trim()));
    }
    let secret = random_secret()?;
    if let Err(error) = stored.and_then(|_| keep_secret(path, secret.expose())) {
        log(&format!(
            "[desktop] {} no se puede usar ({error}); la sesión vale hasta que la app se cierre",
            path.display()
        ));
    }
    Ok(secret)
}

/// Writes a whole file beside the target of `path` and moves it into place.
fn keep_secret(path: &Path, secret: &str) -> io::Result<()> {
    let target = match fs::read_link(path) {
        Ok(link) => path.parent().unwrap_or(Path::new("")).join(link),
        Err(_) => path.to_owned(),
    };
    if let Some(folder) = target.parent() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(folder)?;
    }
    let mut name = target.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = target.with_file_name(name);
    // A leftover of this name would keep its permissions.
    let _ = fs::remove_file(&temporary);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&temporary).and_then(|mut file| {
        file.write_all(secret.as_bytes())?;
        #[cfg(unix)]
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &target)
    });
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// The versioned copy that the gateway runs from, once it is ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Runtime {
    pub launcher: PathBuf,
    pub root: PathBuf,
}

/// What the variables of the core and of the daemon are made of.
pub struct Environment {
    pub state: PathBuf,
    pub port: u16,
    pub console: PathBuf,
    pub libraries: PathBuf,
    pub bootstrap: Secret,
    /// Only the desktop shows it to ask for the drain of an update; it goes to the core alone.
    pub drain_secret: Secret,
    pub session_secret: Secret,
    /// `source_id` of the stop left by the earlier life of the app.
    pub previous_stop_source: String,
    pub desktop_pid: u32,
    /// Start of the desktop process, in milliseconds of the epoch.
    pub desktop_started: f64,
    pub runtime: Mutex<Option<Runtime>>,
    /// The AppImage that the app was opened from.
    pub image: Option<String>,
    /// The transaction that a core started now has to admit, or an empty text.
    pub transaction: Arc<dyn Fn() -> String + Send + Sync>,
}

fn set(variables: &mut Variables, name: &str, value: impl Into<OsString>) {
    variables.push((name.to_owned(), Some(value.into())));
}

impl Environment {
    pub fn logs(&self) -> PathBuf {
        self.state.join("logs")
    }

    fn shared(&self) -> Variables {
        let mut variables = Variables::new();
        set(
            &mut variables,
            "AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN",
            self.bootstrap.expose(),
        );
        set(&mut variables, "AGENTHUB_LOG_DIR", self.logs());
        variables
    }

    pub fn core(&self) -> Variables {
        let mut variables = self.shared();
        let state = &self.state;
        let v = &mut variables;
        set(v, "AGENTHUB_HUB_HOST", CORE_HOST);
        set(v, "AGENTHUB_HUB_PORT", self.port.to_string());
        set(v, "AGENTHUB_LOCAL_MODE", "1");
        set(v, "AGENTHUB_DATABASE_PATH", state.join("hub.db"));
        set(v, "AGENTHUB_RECORDINGS_DIR", state.join("recordings"));
        set(
            v,
            "AGENTHUB_UPDATE_DRAIN_SECRET",
            self.drain_secret.expose(),
        );
        set(v, "AGENTHUB_CONSOLE_DIST", &self.console);
        set(v, "AGENTHUB_MODEL_LIBRARIES", &self.libraries);
        set(v, "AGENTHUB_OAUTH_DIR", state.join("oauth"));
        let redirect = format!("{}/api/oauth/callback", base_url(self.port));
        set(v, "AGENTHUB_OAUTH_REDIRECT_URL", redirect);
        set(v, "AGENTHUB_JWT_SECRET", self.session_secret.expose());
        set(
            v,
            "AGENTHUB_PREVIOUS_STOP_SOURCE",
            &self.previous_stop_source,
        );
        set(v, "AGENTHUB_UPDATE_TX", (self.transaction)());
        if let Some(runtime) = lock(&self.runtime).as_ref() {
            set(v, "AGENTHUB_GATEWAY_RUNTIME", &runtime.launcher);
            set(v, "AGENTHUB_GATEWAY_RUNTIME_ROOT", &runtime.root);
        }
        variables
    }

    pub fn daemon(&self) -> Variables {
        let mut variables = self.shared();
        let v = &mut variables;
        set(v, "AGENTHUBD_LOCAL", "1");
        set(v, "AGENTHUBD_DESKTOP_PID", self.desktop_pid.to_string());
        let started = hub_js::format_number(self.desktop_started);
        set(v, "AGENTHUBD_DESKTOP_STARTED", started);
        set(v, "AGENTHUBD_URL", base_url(self.port));
        set(v, "AGENTHUBD_STATE_DIR", &self.state);
        set(v, "AGENTHUBD_REQUEST_TIMEOUT", "3");
        set(v, "AGENTHUB_ISOLATION", "off");
        if let Some(runtime) = lock(&self.runtime).as_ref() {
            set(v, "AGENTHUB_GATEWAY_RUNTIME", &runtime.launcher);
        }
        if let Some(image) = &self.image {
            set(v, "AGENTHUB_GATEWAY_IMAGE", image);
        }
        // What the watchdog handed to the app is not for its children.
        variables.push(("AGENTHUB_UPDATE_TX".to_owned(), None));
        variables
    }
}

/// `None` when the port can be listened on, else the code of the failure.
pub async fn bind_problem(port: u16) -> Option<&'static str> {
    match TcpListener::bind((CORE_HOST, port)).await {
        Ok(_) => None,
        Err(error) => Some(crate::http::code_of(error.kind()).unwrap_or("error")),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PortDecision {
    Keep,
    /// The app starts again with another port. `stored` is whether the next lives find it in the
    /// file; `line` is for the log.
    Restart {
        port: u16,
        stored: bool,
        line: String,
    },
    Unavailable {
        port: u16,
        problem: &'static str,
    },
}

/// Windows keeps ranges of ports for Hyper-V, WSL and Docker, and listening fails with nobody
/// there. If the port cannot be used and it is not another hub who has it, a fallback is stored.
/// With `AGENTHUB_HUB_PORT` nothing is chosen: that is for the caller to skip.
pub async fn choose_port(state: &Path, port: u16) -> Result<PortDecision, Error> {
    choose_among(state, port, &[DEFAULT_CORE_PORT], &FALLBACK_CORE_PORTS).await
}

async fn choose_among(
    state: &Path,
    port: u16,
    usual: &[u16],
    fallbacks: &[u16],
) -> Result<PortDecision, Error> {
    let Some(problem) = bind_problem(port).await else {
        return Ok(PortDecision::Keep);
    };
    if problem == "EADDRINUSE" && session::answers_as_hub(&base_url(port)).await {
        return Ok(PortDecision::Keep);
    }
    for &other in usual.iter().chain(fallbacks) {
        if other == port || bind_problem(other).await.is_some() {
            continue;
        }
        let mut line = format!(
            "[desktop] el puerto {port} no se puede usar ({problem}); la app se reinicia con el \
             {other}"
        );
        let written = fs::write(port_file(state), other.to_string());
        let stored = written.is_ok();
        if let Err(error) = written {
            line.push_str(&format!(
                ". No se pudo guardar en {} ({error}): vale hasta que la app se cierre",
                port_file(state).display()
            ));
        }
        return Ok(PortDecision::Restart {
            port: other,
            stored,
            line,
        });
    }
    Ok(PortDecision::Unavailable { port, problem })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn a_port_in_use_by_another_moves_to_the_first_free_one() {
        let state = std::env::temp_dir().join(format!("hub-desktop-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&state).unwrap();
        let taken = std::net::TcpListener::bind((CORE_HOST, 0)).unwrap();
        let also = std::net::TcpListener::bind((CORE_HOST, 0)).unwrap();
        let free = std::net::TcpListener::bind((CORE_HOST, 0)).unwrap();
        let port = |listener: &std::net::TcpListener| listener.local_addr().unwrap().port();
        let (taken_port, also_port, free_port) = (port(&taken), port(&also), port(&free));
        drop(free);
        // Whoever has the port answers nothing that looks like a hub.
        std::thread::spawn(move || taken.incoming().for_each(drop));
        let decision = choose_among(&state, taken_port, &[also_port], &[free_port])
            .await
            .unwrap();
        assert!(matches!(decision, PortDecision::Restart { port, .. } if port == free_port));
        assert_eq!(core_port(&state, None), free_port);
        let none = choose_among(&state, also_port, &[also_port], &[])
            .await
            .unwrap();
        assert_eq!(
            none,
            PortDecision::Unavailable {
                port: also_port,
                problem: "EADDRINUSE"
            }
        );
        fs::remove_dir_all(state).unwrap();
    }

    #[tokio::test]
    async fn a_port_that_cannot_be_stored_is_still_taken() {
        let state = std::env::temp_dir().join(format!("hub-desktop-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(state.join("hub-port")).unwrap();
        let taken = std::net::TcpListener::bind((CORE_HOST, 0)).unwrap();
        let free = std::net::TcpListener::bind((CORE_HOST, 0)).unwrap();
        let port = |listener: &std::net::TcpListener| listener.local_addr().unwrap().port();
        let (taken_port, free_port) = (port(&taken), port(&free));
        drop(free);
        std::thread::spawn(move || taken.incoming().for_each(drop));
        let decision = choose_among(&state, taken_port, &[], &[free_port])
            .await
            .unwrap();
        assert!(matches!(
            decision,
            PortDecision::Restart { port, stored: false, ref line }
                if port == free_port && line.contains("hub-port")
        ));
        fs::remove_dir_all(state).unwrap();
    }
}
