//! Entry point of the daemon process.

use std::process::ExitCode;

fn main() -> ExitCode {
    hub_js::process::raise_open_files();
    let daemon = std::thread::Builder::new()
        .name("daemon".to_owned())
        .stack_size(hub_js::JSON_THREAD_STACK)
        .spawn(|| {
            let argv: Vec<String> = std::env::args_os()
                .skip(1)
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect();
            hub_daemon::cli::run(&argv)
        });
    match daemon.map(std::thread::JoinHandle::join) {
        Ok(Ok(code)) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        _ => ExitCode::FAILURE,
    }
}
