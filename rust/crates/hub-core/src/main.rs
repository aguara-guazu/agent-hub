//! Entry point of the local server of the hub.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use hub_core::assembly::Outside;
use hub_core::assistants_client;
use hub_core::companions::Nearby;
use hub_core::start::{SECRETS, Settings, run};
use hub_core::team_client;
use hub_core::web::Network;
use hub_engines::{Key, OpenCode, Person, Programs, Services, TeamCatalog};
use hub_fleet::launch::Launcher;
use hub_infer::Local;
use hub_infer::download::Source;
use hub_infer::model::{IDLE, Shared};
use hub_infer::worker::Program;
use hub_memory::connectors::http::Web;
use hub_memory::data::string;
use hub_store::vault::Vault;

/// The first argument with which this program is the head of the session of a worker.
#[cfg(unix)]
const FLEET_HOST: &str = "fleet-host";
/// The first argument with which this program is the head of one run of a command line program.
const CLI_HOST: &str = "cli-host";

/// This same program, which is the one that is known to be here.
fn launcher(own: &OsString) -> Launcher {
    let host = [own.clone()].into_iter();
    #[cfg(unix)]
    let host = host.chain([FLEET_HOST.into()]);
    Launcher {
        host: host.collect(),
    }
}

/// The program of the models is next to this one, and the desktop tells where its libraries are.
fn models(own: &Path) -> Result<Shared, String> {
    let folder = own.parent().unwrap_or(own);
    let libraries = std::env::var_os("AGENTHUB_MODEL_LIBRARIES").map(PathBuf::from);
    let client = hub_mcp::network::download_client().map_err(|error| error.to_string())?;
    Ok(Shared {
        program: Program {
            executable: folder.join(format!("agenthub-infer{}", std::env::consts::EXE_SUFFIX)),
            libraries: libraries.unwrap_or_else(|| folder.join("lib")),
        },
        source: Source {
            client,
            mirror: None,
        },
        idle: IDLE,
    })
}

/// The one that the person saved for `service`.
fn key(settings: &Settings, service: &'static str) -> Key {
    let vault = Vault::new(settings.memory.clone());
    Arc::new(move || {
        let saved = vault.read(service).ok().flatten()?;
        string(saved.expose().get("api_key"))
    })
}

/// The settings, whose secrets do not stay in the environment.
#[allow(unsafe_code)]
fn settings() -> Result<Settings, String> {
    let secrets = SECRETS.map(|name| {
        // SAFETY: the only other thread is the first one, which waits for this one to end.
        (name, unsafe { hub_js::process::take_variable(name) })
    });
    Settings::read(|name| {
        let secret = secrets.iter().find(|(secret, _)| *secret == name);
        secret.map_or_else(|| std::env::var(name).ok(), |(_, value)| value.clone())
    })
}

fn attend() -> Result<(), String> {
    let settings = settings()?;
    let own = std::env::current_exe().map_err(|error| error.to_string())?;
    let native = Local::new(&settings.memory, models(&own)?);
    let own = OsString::from(own);
    let home = std::env::home_dir().unwrap_or_default();
    let nearby = Arc::new(Nearby::here(&home));
    let web: Arc<dyn Web> = Arc::new(Network::new()?);
    let host = vec![own.clone(), CLI_HOST.into()];
    let readers = Programs::new(
        host.clone(),
        &home,
        &settings.memory,
        key(&settings, "kiro"),
    );
    let readers = Arc::new(readers);
    let engines = Arc::new(Person {
        programs: readers.clone(),
        opencode: OpenCode::new(host.clone(), &home, &settings.memory, web.clone()),
        services: Services::new(web.clone(), key(&settings, "deepseek")),
        native: native.clone(),
    });
    let outside = Outside {
        infer: engines.clone(),
        media: Some(Arc::new(native.clone())),
        web,
        programs: nearby.clone(),
        processes: nearby,
        catalog: Arc::new(TeamCatalog(readers.clone())),
        launcher: launcher(&own),
        turns: host,
        readers: Some(readers),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(hub_js::JSON_THREAD_STACK)
        .build()
        .map_err(|error| error.to_string())?;
    let outcome = runtime.block_on(async {
        let outcome = run(settings, engines.clone(), outside).await;
        engines.opencode.close().await;
        native.close().await;
        outcome
    });
    // What is still blocked does not hold the end of the process.
    runtime.shutdown_background();
    outcome
}

fn main() -> ExitCode {
    hub_js::process::raise_open_files();
    let mut arguments = std::env::args_os().skip(1);
    let first = arguments.next();
    if first.as_ref().is_some_and(|first| first == CLI_HOST) {
        return ExitCode::from(hub_core::cli_host::run(arguments));
    }
    if first
        .as_ref()
        .is_some_and(|first| first == team_client::COMMAND)
    {
        return team_client::run(arguments);
    }
    if first.is_some_and(|first| first == assistants_client::COMMAND) {
        return assistants_client::run(arguments);
    }
    #[cfg(unix)]
    {
        let mut arguments = std::env::args_os().skip(1);
        if arguments.next().is_some_and(|first| first == FLEET_HOST) {
            // It only comes back when the program could not take its place.
            if let Err(error) = hub_fleet::host::run(arguments) {
                eprintln!("{error}");
            }
            return ExitCode::FAILURE;
        }
    }
    // The first thread of Windows has less stack than a deep JSON value needs.
    let core = std::thread::Builder::new()
        .name("core".to_owned())
        .stack_size(hub_js::JSON_THREAD_STACK)
        .spawn(attend);
    let outcome = match core.map(std::thread::JoinHandle::join) {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => Err("el servidor local terminó de forma inesperada".to_owned()),
        Err(error) => Err(error.to_string()),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("[core] error: {message}");
            ExitCode::FAILURE
        }
    }
}
