//! Declares the commands of the app, which no page may call until a capability lets it.

use std::process::ExitCode;

fn main() -> ExitCode {
    // The process taps of CoreAudio are of macOS 14.2, and the app opens from macOS 13.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-bins=-Wl,-weak_framework,CoreAudio");
    }
    // Its version is the one of the app, and a change of it alone would not build it again.
    println!("cargo:rerun-if-changed=../../../desktop/package.json");
    let commands = tauri_build::AppManifest::new().commands(&["bridge"]);
    let attributes = tauri_build::Attributes::new().app_manifest(commands);
    match tauri_build::try_build(attributes) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}
