//! The head of the session of a worker, by itself.

use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(unix)]
    if let Err(error) = hub_fleet::host::run(std::env::args_os().skip(1)) {
        eprintln!("{error}");
    }
    ExitCode::FAILURE
}
