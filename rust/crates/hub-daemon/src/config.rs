//! Where the daemon lives and how it behaves (`config.ts`), from arguments, `AGENTHUBD_*`
//! variables and defaults, in that order. The machine token is not held here, except
//! `AGENTHUBD_TOKEN`, which is read into memory and never written.

use std::path::{Path, PathBuf};

use hub_js::path::is_absolute;

use crate::Error;
use crate::paths::Under;

pub const APP_NAME: &str = "agenthub";
pub const ENV_PREFIX: &str = "AGENTHUBD_";
pub const DEFAULT_CONTROL_PLANE_URL: &str = "http://127.0.0.1:8765";
pub const DEFAULT_GATEWAY_BASE_PORT: i64 = 8787;
pub const TRANSPORT_STDIO: &str = "stdio";
pub const TRANSPORT_HTTP: &str = "http";
/// Names the stable launcher; set by the desktop app only when it left it in place.
pub const GATEWAY_RUNTIME_ENV: &str = "AGENTHUB_GATEWAY_RUNTIME";
/// The AppImage of the app that started this process: its children do not have `APPIMAGE`, which
/// other programs would take for theirs.
pub const GATEWAY_IMAGE_ENV: &str = "AGENTHUB_GATEWAY_IMAGE";

/// The environment and the facts of this machine that configuration depends on.
pub struct System<'a> {
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub home: PathBuf,
}

impl System<'_> {
    fn raw(&self, name: &str, default: &str) -> String {
        let value = (self.env)(&format!("{ENV_PREFIX}{name}"));
        value.as_deref().unwrap_or(default).trim().to_owned()
    }

    fn set_or(&self, name: &str, fallback: PathBuf) -> PathBuf {
        (self.env)(name).map_or(fallback, PathBuf::from)
    }
}

/// The state directory of this operating system; the one of the desktop app wins when it is
/// enrolled.
pub fn default_state_dir(system: &System<'_>) -> PathBuf {
    let home = &system.home;
    let desktop = if cfg!(target_os = "macos") {
        home.under("Library/Application Support/Agent Hub")
    } else if cfg!(windows) {
        system
            .set_or("APPDATA", home.under("AppData/Roaming"))
            .join("Agent Hub")
    } else {
        system
            .set_or("XDG_CONFIG_HOME", home.join(".config"))
            .join("Agent Hub")
    };
    if desktop.join("credentials.json").exists() {
        desktop
    } else if cfg!(target_os = "macos") {
        home.under("Library/Application Support").join(APP_NAME)
    } else if cfg!(windows) {
        system
            .set_or("LOCALAPPDATA", home.under("AppData/Local"))
            .join(APP_NAME)
            .join(APP_NAME)
    } else {
        system
            .set_or("XDG_STATE_HOME", home.under(".local/state"))
            .join(APP_NAME)
    }
}

/// The base of the API, whether the URL of the control plane ends in `/api` or not.
pub fn api_base(control_plane_url: &str) -> Result<String, Error> {
    let base = control_plane_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(Error(
            "la URL del control plane no puede estar vacía".into(),
        ));
    }
    Ok(if base.ends_with("/api") {
        base.to_owned()
    } else {
        format!("{base}/api")
    })
}

/// How a client starts the stdio bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayLaunch {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

pub fn stable_gateway_runtime(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let path = PathBuf::from(env(GATEWAY_RUNTIME_ENV)?.trim());
    (is_absolute(&path) && path.exists()).then_some(path)
}

/// What a client is told to run. With the stable launcher it is the command 1.0.x wrote, so that
/// updating and going back rewrite nothing; without it, this binary or its AppImage.
pub fn gateway_launch(env: &dyn Fn(&str) -> Option<String>, executable: &Path) -> GatewayLaunch {
    let given = |name| {
        let path = env(name)?.trim().to_owned();
        (!path.is_empty()).then_some(path)
    };
    let image = given(GATEWAY_IMAGE_ENV).or_else(|| given("APPIMAGE"));
    let stable = stable_gateway_runtime(env).filter(|_| image.is_none());
    let variables = match stable {
        Some(_) => vec![("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned())],
        None => Vec::new(),
    };
    let command = image.unwrap_or_else(|| {
        let path = stable.as_deref().unwrap_or(executable);
        path.to_string_lossy().into_owned()
    });
    GatewayLaunch {
        command,
        args: vec!["--agenthub-headless".to_owned()],
        env: variables,
    }
}

#[derive(Clone, PartialEq)]
pub struct DaemonConfig {
    pub control_plane_url: String,
    pub state_dir: PathBuf,
    pub home: PathBuf,
    pub gateway_host: String,
    pub gateway_base_port: i64,
    pub gateway_path: String,
    pub gateway_transport: String,
    pub poll_seconds: i64,
    pub roster_seconds: i64,
    pub request_timeout: f64,
    pub token_from_env: String,
    pub local: bool,
    pub hub_host: String,
    pub hub_port: i64,
    pub console_dist: String,
}

/// The token is left out.
impl std::fmt::Debug for DaemonConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonConfig")
            .field("control_plane_url", &self.control_plane_url)
            .field("state_dir", &self.state_dir)
            .field("home", &self.home)
            .field("gateway_host", &self.gateway_host)
            .field("gateway_base_port", &self.gateway_base_port)
            .field("gateway_path", &self.gateway_path)
            .field("gateway_transport", &self.gateway_transport)
            .field("poll_seconds", &self.poll_seconds)
            .field("roster_seconds", &self.roster_seconds)
            .field("request_timeout", &self.request_timeout)
            .field("token_from_env", &"<redacted>")
            .field("local", &self.local)
            .field("hub_host", &self.hub_host)
            .field("hub_port", &self.hub_port)
            .field("console_dist", &self.console_dist)
            .finish()
    }
}

impl DaemonConfig {
    pub fn api_base(&self) -> Result<String, Error> {
        api_base(&self.control_plane_url)
    }

    pub fn hub_url(&self) -> String {
        format!("http://{}:{}", self.hub_host, self.hub_port)
    }

    /// The client starts the bridge and no port is open.
    pub fn stdio_gateway(&self) -> bool {
        self.gateway_transport == TRANSPORT_STDIO
    }

    pub fn gateway_url(&self, port: u16) -> String {
        format!("http://{}:{port}{}", self.gateway_host, self.gateway_path)
    }

    /// `launch` completed with what one agent's bridge needs.
    pub fn gateway_args(&self, launch: GatewayLaunch, agent_id: &str) -> GatewayLaunch {
        let mut launch = launch;
        let state_dir = self.state_dir.to_string_lossy();
        launch
            .args
            .extend(["gateway", "--agent", agent_id, "--state-dir", &state_dir].map(str::to_owned));
        launch
    }
}

#[derive(Clone, Debug, Default)]
pub struct LoadOptions {
    pub control_plane_url: Option<String>,
    pub state_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub local: bool,
}

/// `Number.parseInt`: an optional sign and the leading digits.
fn parse_int(text: &str) -> Option<i64> {
    let (sign, digits) = match text.as_bytes().first() {
        Some(b'-') => (-1, &text[1..]),
        Some(b'+') => (1, &text[1..]),
        _ => (1, text),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse::<i64>().ok().map(|value| value * sign)
}

/// `Number.parseFloat`: the longest leading decimal literal.
fn parse_float(text: &str) -> Option<f64> {
    (1..=text.len())
        .rev()
        .filter(|end| text.is_char_boundary(*end))
        .map(|end| &text[..end])
        .filter(|part| {
            part.bytes()
                .all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte))
        })
        .find_map(|part| part.parse().ok())
}

fn not_a(kind: &str, name: &str, raw: &str) -> Error {
    let shown = hub_js::stringify(&crate::js::text(raw));
    Error(format!(
        "{ENV_PREFIX}{name} tiene que ser {kind}, no {shown}"
    ))
}

pub fn load_config(options: LoadOptions, system: &System<'_>) -> Result<DaemonConfig, Error> {
    let int = |name: &str, default: i64| {
        let raw = system.raw(name, "");
        if raw.is_empty() {
            return Ok(default);
        }
        parse_int(&raw).ok_or_else(|| not_a("un número entero", name, &raw))
    };
    let float = |name: &str, default: f64| {
        let raw = system.raw(name, "");
        if raw.is_empty() {
            return Ok(default);
        }
        parse_float(&raw).ok_or_else(|| not_a("un número", name, &raw))
    };
    let flag = system.raw("LOCAL", "").to_lowercase();
    let local = options.local || !matches!(flag.as_str(), "" | "0" | "false" | "no");
    let hub_host = system.raw("HUB_HOST", "127.0.0.1");
    let hub_port = int("HUB_PORT", 8765)?;
    let url = options
        .control_plane_url
        .filter(|url| !url.is_empty())
        .or_else(|| Some(system.raw("URL", "")).filter(|url| !url.is_empty()))
        .unwrap_or_else(|| match local {
            true => format!("http://{hub_host}:{hub_port}"),
            false => DEFAULT_CONTROL_PLANE_URL.to_owned(),
        });
    let transport = Some(system.raw("GATEWAY_TRANSPORT", ""))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| TRANSPORT_STDIO.to_owned())
        .to_lowercase();
    if ![TRANSPORT_STDIO, TRANSPORT_HTTP].contains(&transport.as_str()) {
        let shown = hub_js::stringify(&crate::js::text(&transport));
        return Err(Error(format!(
            "{ENV_PREFIX}GATEWAY_TRANSPORT tiene que ser uno de stdio, http, no {shown}"
        )));
    }
    let directory = |name: &str, given: Option<PathBuf>, fallback: &dyn Fn() -> PathBuf| {
        given.unwrap_or_else(|| {
            let raw = system.raw(name, "");
            match raw.is_empty() {
                true => fallback(),
                false => Path::new(&raw).to_owned(),
            }
        })
    };
    Ok(DaemonConfig {
        control_plane_url: url,
        state_dir: directory("STATE_DIR", options.state_dir, &|| {
            default_state_dir(system)
        }),
        home: directory("HOME_DIR", options.home, &|| system.home.clone()),
        gateway_host: system.raw("GATEWAY_HOST", "127.0.0.1"),
        gateway_base_port: int("GATEWAY_PORT", DEFAULT_GATEWAY_BASE_PORT)?,
        gateway_path: system.raw("GATEWAY_PATH", "/mcp"),
        gateway_transport: transport,
        poll_seconds: int("POLL_SECONDS", 25)?,
        roster_seconds: int("ROSTER_SECONDS", 30)?,
        request_timeout: float("REQUEST_TIMEOUT", 40.0)?,
        token_from_env: system.raw("TOKEN", ""),
        local,
        hub_host,
        hub_port,
        console_dist: system.raw("CONSOLE_DIST", ""),
    })
}
