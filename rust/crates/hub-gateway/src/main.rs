//! Entry point of the gateway process.

use std::process::ExitCode;

fn main() -> ExitCode {
    let gateway = std::thread::Builder::new()
        .name("gateway".to_owned())
        .stack_size(hub_js::JSON_THREAD_STACK)
        .spawn(|| {
            let argv: Vec<String> = std::env::args_os()
                .skip(1)
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            hub_gateway::headless::run_headless(&argv, |name| std::env::var(name).ok())
        });
    let outcome = match gateway.map(std::thread::JoinHandle::join) {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => Err("el gateway terminó de forma inesperada".to_owned()),
        Err(error) => Err(error.to_string()),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
