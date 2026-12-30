//! Entry point of the local server of the hub.

use std::process::ExitCode;
use std::sync::Arc;

use hub_core::assembly::{Absent, Outside};
use hub_core::companions::Nearby;
use hub_core::start::{Settings, run};
use hub_core::web::Network;

fn attend() -> Result<(), String> {
    let settings = Settings::read(|name| std::env::var(name).ok())?;
    let outside = Outside {
        infer: Arc::new(Absent),
        web: Arc::new(Network::new()?),
        programs: Arc::new(Nearby::here(&std::env::home_dir().unwrap_or_default())),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(hub_js::JSON_THREAD_STACK)
        .build()
        .map_err(|error| error.to_string())?;
    let outcome = runtime.block_on(run(settings, Arc::new(Absent), outside));
    // What is still blocked does not hold the end of the process.
    runtime.shutdown_background();
    outcome
}

fn main() -> ExitCode {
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
