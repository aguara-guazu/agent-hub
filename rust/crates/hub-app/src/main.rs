//! The desktop app: `main.ts` of 1.0.3 on Tauri. What it does without windows is in `hub-desktop`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod bridge;
mod dialogs;
mod downloads;
mod facts;
mod notices;
mod picker;
mod power;
#[cfg(debug_assertions)]
mod probe;
#[cfg(not(debug_assertions))]
mod probe {
    pub fn run(_: &tauri::WebviewWindow) {}
}
mod question;
mod shell;
mod studio;
mod surface;
mod system;
#[cfg(windows)]
mod webview;
mod window;

use std::process::ExitCode;

/// The CLI of the daemon, with the input and the output of who started this process.
fn headless(arguments: &[String]) -> ExitCode {
    let arguments = arguments.to_vec();
    let daemon = std::thread::Builder::new()
        .name("daemon".to_owned())
        .stack_size(hub_js::JSON_THREAD_STACK)
        .spawn(move || hub_daemon::cli::run(&arguments));
    match daemon.map(std::thread::JoinHandle::join) {
        Ok(Ok(code)) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        _ => ExitCode::FAILURE,
    }
}

fn main() -> ExitCode {
    hub_js::process::raise_open_files();
    let arguments: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    // Before anything of the app: the single instance would take this process for another window.
    if let Some(arguments) = hub_desktop::entry::headless_arguments(&arguments) {
        return headless(arguments);
    }
    app::run(arguments)
}
