//! The commands that work over the state of the daemon.

use std::cell::Cell;
use std::io::{BufRead, IsTerminal, Write};
#[cfg(unix)]
use std::sync::Arc;
use std::time::{Duration, Instant};

use hub_js::JsValue;
use tokio::sync::watch;

use super::{Arguments, EXIT_ERROR, EXIT_OK, say, variable, warn};
use crate::Error;
use crate::adapters::{Applied, sweep_stale_temporaries};
use crate::app::{DaemonApp, Pass, SyncReport, diff_for, normalize_tool_name};
#[cfg(unix)]
use crate::chat::line::{Key, LineEditor};
use crate::chat::tui::console::HiddenInput;
#[cfg(unix)]
use crate::chat::tui::console::{Cooked, RawMode};
use crate::consumption::{Sources, run_consumption_collectors};
use crate::js::field;
use crate::sync::Source;

/// Pause between two looks of the loop of `run`.
const TICK: Duration = Duration::from_secs(1);
/// How often a hidden desktop app lets the loop of `run` sync.
const HIDDEN_INTERVAL: Duration = Duration::from_secs(15);
const VISIBILITY_AGE: f64 = 45_000.0;
const NO_AGENTS: &str =
    "No hay agentes registrados para esta máquina. Ejecutá 'agenthub enroll' primero.";

fn label(cli_kind: &str) -> &str {
    match cli_kind {
        "claude_code" => "Claude Code",
        "codex_cli" => "Codex CLI",
        "gemini_cli" => "Gemini CLI",
        "antigravity" => "Antigravity",
        "kiro" => "Kiro",
        "claude_desktop" => "Claude Desktop",
        "opencode" => "OpenCode",
        other => other,
    }
}

fn counts(applied: &Applied) -> String {
    let mut parts = vec![format!("{} archivos escritos", applied.written.len())];
    let optional = [
        (applied.removed.len(), "borrados"),
        (applied.adopted.len(), "regiones adoptadas"),
        (applied.drift.len(), "con deriva, sin pisar"),
    ];
    parts.extend(
        optional
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, noun)| format!("{count} {noun}")),
    );
    parts.join(", ")
}

fn describe_pass(item: &Pass) -> String {
    if !item.skipped.is_empty() {
        return item.skipped.clone();
    }
    match &item.applied {
        Some(applied) => counts(applied),
        None if item.changes.is_empty() => "sin cambios".to_owned(),
        None => format!("{} cambios pendientes", item.changes.len()),
    }
}

fn describe_outcome(item: &Pass) -> String {
    let error = &item.outcome.error;
    match item.outcome.source {
        Source::ControlPlane => "snapshot nuevo del control plane".to_owned(),
        Source::NotModified => "sin cambios (304)".to_owned(),
        Source::Disk => format!("modo degradado: snapshot en disco ({error})"),
        Source::Missing => format!("sin snapshot ({error})"),
    }
}

fn heading(app: &DaemonApp, item: &Pass) -> String {
    let place = if app.config.stdio_gateway() {
        "stdio".to_owned()
    } else {
        format!("puerto {}", item.port)
    };
    let kind = label(&item.agent.cli_kind);
    format!("{kind}  [{}]  {place}", item.agent.id)
}

fn print_external_skills(report: &SyncReport) {
    if !report.external_error.is_empty() {
        warn(&format!(
            "biblioteca de skills: no se pudo reportar ({})",
            report.external_error
        ));
    }
    let Some(outcome) = &report.external_skills else {
        return;
    };
    let scan = report.external_scan.as_ref();
    let parts: Vec<String> = [
        ("nuevas", &outcome.created),
        ("actualizadas", &outcome.updated),
        ("dadas de baja", &outcome.removed),
    ]
    .into_iter()
    .filter(|(_, slugs)| !slugs.is_empty())
    .map(|(title, slugs)| format!("{title}: {}", slugs.join(", ")))
    .collect();
    if !parts.is_empty() {
        let root = scan.map_or_else(String::new, |scan| scan.root.display().to_string());
        say(&format!(
            "biblioteca de skills ({root}): {}",
            parts.join("; ")
        ));
    }
    for (slug, reason) in &outcome.skipped {
        warn(&format!("biblioteca de skills: {slug} omitida: {reason}"));
    }
    for (name, reason) in scan.map_or(&[][..], |scan| &scan.ignored) {
        warn(&format!("biblioteca de skills: {name} ignorada: {reason}"));
    }
}

fn print_sync(app: &DaemonApp, report: &SyncReport) {
    if !report.bootstrap_error.is_empty() {
        warn(&format!(
            "modo degradado: el control plane no contesta ({}). Se usa el último estado en disco.",
            report.bootstrap_error
        ));
    }
    print_external_skills(report);
    if report.agents.is_empty() {
        say(NO_AGENTS);
        return;
    }
    for item in &report.agents {
        say(&heading(app, item));
        say(&format!("  snapshot: {}", describe_outcome(item)));
        if !item.snapshot_hash.is_empty() {
            let short: String = item.snapshot_hash.chars().take(16).collect();
            say(&format!("  hash:     {short}"));
        }
        say(&format!("  aplicado:  {}", describe_pass(item)));
        let applied = item.applied.iter().flat_map(|applied| &applied.drift);
        for drift in item.drift.iter().chain(applied) {
            warn(&format!(
                "  deriva:   {} [{}]: {}",
                drift.path, drift.region, drift.reason
            ));
        }
        say("");
    }
}

/// One line of the terminal, without echo when `secret`. Empty at the end of the input.
fn ask(question: &str, secret: bool) -> Result<String, Error> {
    let mut output = std::io::stdout().lock();
    let _ = write!(output, "{question}").and_then(|()| output.flush());
    let terminal = std::io::stdin().is_terminal();
    #[cfg(unix)]
    if secret && terminal {
        return ask_secret();
    }
    let hidden = (secret && terminal)
        .then(HiddenInput::enter)
        .transpose()
        .map_err(|error| Error(error.to_string()))?;
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|error| Error(error.to_string()))?;
    drop(hidden);
    if secret {
        let _ = writeln!(output);
    }
    line.truncate(line.trim_end_matches(['\r', '\n']).len());
    Ok(line)
}

/// A line read in raw mode without echo, so it has no limit and Ctrl-C leaves the terminal as it
/// was.
#[cfg(unix)]
fn ask_secret() -> Result<String, Error> {
    use std::io::Read;
    use tokio::signal::unix::SignalKind;

    let failed = |error: std::io::Error| Error(error.to_string());
    let cooked = Arc::new(Cooked::capture().map_err(failed)?);
    restore_when_signalled(cooked.clone()).map_err(failed)?;
    let raw = RawMode::enter_input().map_err(failed)?;
    let mut keyboard = std::io::stdin().lock();
    let mut editor = LineEditor::default();
    let mut read = [0; 1024];
    let answer = loop {
        let count = keyboard.read(&mut read).map_err(failed)?;
        if count == 0 {
            break Some(String::new());
        }
        let fed = editor.feed(read.get(..count).unwrap_or_default(), usize::MAX);
        let found = fed.keys.into_iter().find_map(|key| match key {
            Key::Line(line) => Some(Some(line)),
            Key::End => Some(Some(String::new())),
            Key::Interrupt => Some(None),
            Key::Suspend => None,
        });
        if let Some(found) = found {
            break found;
        }
    };
    drop(raw);
    let _ = writeln!(std::io::stdout());
    match answer {
        Some(line) => Ok(line),
        // The process ends by the signal the key stands for.
        None => cooked.end_by(SignalKind::interrupt()),
    }
}

/// Ends the process by SIGINT or SIGTERM with the terminal as it is now. The handlers stay for the
/// rest of the process, so this is only for a command that ends after its question.
#[cfg(unix)]
fn restore_when_signalled(cooked: Arc<Cooked>) -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    // The caller blocks its runtime while it reads, so the signals need one of their own.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (mut interrupt, mut terminate) = {
        let _inside = runtime.enter();
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    std::thread::Builder::new().spawn(move || {
        let kind = runtime.block_on(async {
            tokio::select! {
                _ = interrupt.recv() => SignalKind::interrupt(),
                _ = terminate.recv() => SignalKind::terminate(),
            }
        });
        cooked.end_by(kind)
    })?;
    Ok(())
}

pub(super) async fn enroll(app: &DaemonApp, arguments: &Arguments) -> Result<i32, Error> {
    let hostname = arguments
        .hostname
        .clone()
        .unwrap_or_else(hub_gateway::platform::host_name);
    let result = if let Some(token) = &arguments.token {
        app.enroll_with_token(token, &hostname).await?
    } else {
        let Some(email) = &arguments.email else {
            warn("hace falta --token, o --email para enrolar la máquina");
            return Ok(EXIT_ERROR);
        };
        let given = arguments.password.clone();
        let mut password = given
            .or_else(|| variable("AGENTHUBD_PASSWORD"))
            .unwrap_or_default();
        if password.is_empty() {
            password = ask(&format!("Contraseña de {email}: "), true)?;
        }
        if password.is_empty() {
            warn("hace falta una contraseña para enrolar la máquina");
            return Ok(EXIT_ERROR);
        }
        app.enroll(email, &password, &hostname).await?
    };
    say(&format!(
        "Máquina enrolada: {} ({})",
        result.hostname, result.machine_id
    ));
    say(&format!("Usuario:          {}", result.user_email));
    say(&format!(
        "Control plane:    {}",
        app.config.control_plane_url
    ));
    say(&format!(
        "Token del daemon: guardado en {} con permisos 0600",
        result.credentials_path.display()
    ));
    say("");
    say("CLIs detectados en esta máquina:");
    print_clients(app, &result.detected);
    say("");
    if !result.register_error.is_empty() {
        warn(&format!(
            "la máquina quedó enrolada, pero no se pudieron registrar los agentes: {}",
            result.register_error
        ));
        return Ok(EXIT_ERROR);
    }
    if !result.registered.is_empty() {
        say("Agentes registrados en el control plane:");
        for agent in &result.registered {
            let state = if agent.enabled {
                "habilitado"
            } else {
                "apagado en la consola"
            };
            let kind = label(&agent.cli_kind);
            say(&format!("  {kind:<12} {}  ({state})", agent.id));
        }
    }
    Ok(EXIT_OK)
}

fn print_clients(app: &DaemonApp, detected: &crate::detection::Clients) {
    for client in &detected.found {
        let kind = label(&client.cli_kind);
        say(&format!(
            "  sí  {kind:<12} {}",
            client.config_path.display()
        ));
    }
    for missing in &detected.missing {
        let kind = label(missing);
        say(&format!(
            "  no  {kind:<12} sin configuración en {}",
            app.config.home.display()
        ));
    }
}

pub(super) async fn sync(app: &DaemonApp) -> Result<i32, Error> {
    let report = app.sync_once(true, 0).await?;
    print_sync(app, &report);
    let failed = !report.bootstrap_error.is_empty() && report.agents.is_empty();
    Ok(if failed { EXIT_ERROR } else { EXIT_OK })
}

pub(super) async fn plan(app: &DaemonApp) -> Result<i32, Error> {
    let report = app.sync_once(false, 0).await?;
    if !report.bootstrap_error.is_empty() {
        warn(&format!(
            "modo degradado: el control plane no contesta ({}). El plan usa el snapshot en disco.",
            report.bootstrap_error
        ));
    }
    if report.agents.is_empty() {
        say(NO_AGENTS);
        return Ok(EXIT_OK);
    }
    let mut total = 0;
    for item in &report.agents {
        say(&heading(app, item));
        if !item.skipped.is_empty() {
            say(&format!("  {}", item.skipped));
            say("");
            continue;
        }
        if item.changes.is_empty() {
            say("  sin cambios: la configuración ya coincide con el snapshot");
        }
        for change in &item.changes {
            total += 1;
            if change.summary.is_empty() {
                say(&format!("  {}", change.path.display()));
            } else {
                say(&format!("  {}", change.summary));
            }
            for line in diff_for(change).split('\n') {
                say(&format!("    {line}"));
            }
        }
        for drift in &item.drift {
            warn(&format!(
                "  deriva: {} [{}]: {}",
                drift.path, drift.region, drift.reason
            ));
        }
        say("");
    }
    say(&format!(
        "{total} cambios propuestos. No se escribió nada: para aplicarlos, 'agenthub sync --once'."
    ));
    Ok(EXIT_OK)
}

fn items(snapshot: Option<&JsValue>, key: &str) -> usize {
    match snapshot.and_then(|snapshot| snapshot.get(key)) {
        Some(JsValue::Array(items)) => items.len(),
        _ => 0,
    }
}

pub(super) fn status(app: &DaemonApp) -> Result<i32, Error> {
    say(&format!(
        "Estado del daemon    {}",
        app.state.root().display()
    ));
    say(&format!(
        "HOME                 {}",
        app.config.home.display()
    ));
    let transport = if app.config.stdio_gateway() {
        "stdio (cada CLI lanza su puente; no hay ningún puerto abierto)".to_owned()
    } else {
        format!(
            "http (un listener con token por agente, desde el puerto {})",
            app.config.gateway_base_port
        )
    };
    say(&format!("Transporte           {transport}"));
    say("Ejecución            procesos locales y conexiones Streamable HTTP");
    match app.state.load_credentials() {
        None => warn("Abrí Agent Hub para preparar el servicio y detectar tus clientes."),
        Some(credentials) => {
            say(&format!(
                "Servicio local       {}",
                credentials.control_plane_url
            ));
            say(&format!("Máquina              {}", credentials.machine_id));
            say(&format!("Usuario              {}", credentials.user_email));
            say("Token del daemon     presente (0600)");
        }
    }
    say("");
    say("CLIs en esta máquina:");
    print_clients(app, &app.detect_clis());
    say("");
    let agents = app.cached_agents();
    if agents.is_empty() {
        say("No hay agentes registrados. Ejecutá 'agenthub enroll' o 'agenthub sync --once'.");
        return Ok(EXIT_OK);
    }
    say("Agentes registrados:");
    for agent in agents {
        let snapshot = app.state.load_snapshot(&agent.id);
        let snapshot = snapshot.as_ref();
        let kind = label(&agent.cli_kind);
        say(&format!("  {kind:<12} {}", agent.id));
        let enabled = if agent.enabled {
            "sí"
        } else {
            "no (apagado en la consola)"
        };
        say(&format!("      habilitado:  {enabled}"));
        say(&format!(
            "      gateway:     {}",
            app.gateway_pointer(&agent.id)?
        ));
        let hash = snapshot.map(|snapshot| field(snapshot, "snapshot_hash"));
        let hash = hash.filter(|hash| !hash.is_empty());
        say(&format!(
            "      hash:        {}",
            hash.as_deref().unwrap_or("(sin snapshot)")
        ));
        say(&format!(
            "      expone:      {} servers, {} skills, {} apagados",
            items(snapshot, "servers"),
            items(snapshot, "skills"),
            items(snapshot, "denied")
        ));
    }
    Ok(EXIT_OK)
}

pub(super) fn why(app: &DaemonApp, arguments: &Arguments) -> i32 {
    let Some(tool) = &arguments.tool else {
        warn("hace falta el nombre de la herramienta");
        return EXIT_ERROR;
    };
    let explanations = app.explain_tool(tool);
    if explanations.is_empty() {
        say(&format!(
            "Ninguno de los agentes de esta máquina conoce la herramienta '{}'. Puede que el \
             nombre esté mal escrito, o que el daemon todavía no haya sincronizado: ejecutá \
             'agenthub sync --once' y volvé a intentar.",
            normalize_tool_name(tool)
        ));
        return EXIT_OK;
    }
    for (agent, phrase) in explanations {
        say(&format!("{}  [{}]", label(&agent.cli_kind), agent.id));
        say(&format!("  {phrase}"));
        say("");
    }
    EXIT_OK
}

/// The desktop app that launched this daemon and whose window is hidden. Visibility only changes
/// the pace of the loop: anything stale, unreadable or of another instance keeps the normal one.
fn desktop_hidden(app: &DaemonApp) -> bool {
    let number = |name: &str| variable(name).and_then(|value| value.trim().parse::<f64>().ok());
    let (Some(pid), Some(started)) = (
        number("AGENTHUBD_DESKTOP_PID"),
        number("AGENTHUBD_DESKTOP_STARTED"),
    ) else {
        return false;
    };
    let parent = hub_gateway::platform::parent_id().map(f64::from);
    if variable("AGENTHUB_STDIN_LIFELINE").as_deref() != Some("1")
        || !parent.is_ok_and(|parent| parent == pid)
        || pid <= 1.0
        || !started.is_finite()
        || started <= 0.0
    {
        return false;
    }
    let path = app.config.state_dir.join("desktop-visibility.json");
    let Some(value) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| hub_js::parse(&text).ok())
    else {
        return false;
    };
    let read = |key: &str| match value.get(key) {
        Some(JsValue::Number(found)) => Some(*found),
        _ => None,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_millis() as f64);
    read("pid") == Some(pid)
        && read("started") == Some(started)
        && value.get("visible") == Some(&JsValue::Bool(false))
        && read("at").is_some_and(|at| {
            at.fract() == 0.0 && at <= now && at >= started && now - at <= VISIBILITY_AGE
        })
}

/// Turns `stop` on with the signals that end the daemon and, with the lifeline of the desktop
/// app, with the end of the standard input.
fn watch_for_stop(stop: &watch::Sender<bool>) -> Result<(), Error> {
    let signalled = stop.clone();
    tokio::spawn(async move {
        hub_gateway::platform::asked_to_leave().await;
        signalled.send_replace(true);
    });
    if variable("AGENTHUB_STDIN_LIFELINE").as_deref() == Some("1") {
        let orphaned = stop.clone();
        std::thread::Builder::new()
            .name("lifeline".to_owned())
            .spawn(move || {
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                orphaned.send_replace(true);
            })
            .map_err(|error| Error(error.to_string()))?;
    }
    Ok(())
}

pub(super) async fn run(app: &DaemonApp, arguments: &Arguments) -> Result<i32, Error> {
    if app.config.local && app.state.load_credentials().is_none() {
        let bootstrap = variable("AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN").unwrap_or_default();
        if bootstrap.is_empty() {
            return Err(Error(
                "falta AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN para preparar el hub local".into(),
            ));
        }
        app.enroll_local(&bootstrap, &hub_gateway::platform::host_name())
            .await?;
    }
    let (stop, stopped) = watch::channel(false);
    watch_for_stop(&stop)?;
    sweep_stale_temporaries(&app.config.home);

    let changed = Cell::new(false);
    let sources = Sources {
        home: app.config.home.clone(),
        claude_dir: variable("CLAUDE_CONFIG_DIR").filter(|path| !path.is_empty()),
        codex_dir: variable("CODEX_HOME").filter(|path| !path.is_empty()),
    };
    let mut collectors_stop = stopped.clone();
    let background = async {
        tokio::join!(
            app.watch_library(&stopped, || changed.set(true)),
            run_consumption_collectors(&app.state, &sources, &mut collectors_stop),
        );
        std::future::pending::<()>().await;
    };
    let passes = async {
        let first = app.sync_once(true, 0).await?;
        print_sync(app, &first);
        if app.config.stdio_gateway() {
            say(
                "Transporte stdio: este proceso no abre ningún puerto. Cada CLI lanza su propio gateway.",
            );
        }
        say("Listo. Ctrl-C para salir.");

        let mut stop = stopped.clone();
        let mut cycles = 1;
        let mut last_sync = Instant::now();
        while !*stop.borrow() && (arguments.max_cycles == 0 || cycles < arguments.max_cycles) {
            tokio::select! {
                () = tokio::time::sleep(TICK) => {}
                _ = stop.wait_for(|stopped| *stopped) => break,
            }
            if !changed.get() && last_sync.elapsed() < HIDDEN_INTERVAL && desktop_hidden(app) {
                continue;
            }
            changed.set(false);
            let pass = app.sync_once(true, 0).await?;
            cycles += 1;
            last_sync = Instant::now();
            print_external_skills(&pass);
        }
        say("Daemon apagado.");
        Ok::<_, Error>(EXIT_OK)
    };
    tokio::select! {
        code = passes => code,
        () = background => Ok(EXIT_OK),
    }
}

/// The stdio bridge of one agent, with the credentials of this machine.
pub(super) fn gateway(app: &DaemonApp, arguments: &Arguments) -> Result<i32, Error> {
    let Some(agent) = &arguments.agent else {
        warn("hace falta --agent para el puente");
        return Ok(EXIT_ERROR);
    };
    let credentials = app.state.load_credentials();
    let oauth = app.config.state_dir.join("oauth");
    let env = |name: &str| match (name, &credentials) {
        ("AGENTHUBD_URL", Some(credentials)) => Some(credentials.control_plane_url.clone()),
        ("AGENTHUB_GATEWAY_TOKEN", Some(credentials)) => Some(credentials.token.clone()),
        ("AGENTHUB_OAUTH_DIR", _) => {
            variable(name).or_else(|| Some(oauth.to_string_lossy().into_owned()))
        }
        _ => variable(name),
    };
    let argv = [
        "--agent".to_owned(),
        agent.clone(),
        "--snapshot".to_owned(),
        app.state
            .snapshot_path(agent)
            .to_string_lossy()
            .into_owned(),
    ];
    hub_gateway::headless::run_headless(&argv, env).map_err(Error)?;
    Ok(EXIT_OK)
}

/// Takes out of every client what the hub wrote, for the uninstaller.
pub(super) fn cleanup(app: &DaemonApp) -> Result<i32, Error> {
    let applied = app.clean_all()?;
    say(&counts(&applied));
    for drift in &applied.drift {
        warn(&format!(
            "  deriva:   {} [{}]: {}",
            drift.path, drift.region, drift.reason
        ));
    }
    Ok(EXIT_OK)
}
