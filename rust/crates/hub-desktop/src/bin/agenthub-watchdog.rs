//! The watchdog of the rollback as a program of its own, started by
//! `hub_desktop::update::watchdog::prepare` from a copy outside the installed bundle.

use std::process::ExitCode;

#[cfg(unix)]
fn main() -> ExitCode {
    use hub_desktop::update::watchdog;

    let args: Vec<String> = std::env::args().skip(1).collect();
    match watchdog::parse_args(&args).and_then(|args| watchdog::run(&args)) {
        Ok(_) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    // Windows and Linux replace their installation without an exchange to take back.
    ExitCode::FAILURE
}
