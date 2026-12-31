//! `entry.ts`: the executable of the app also runs the CLI of the daemon, for the bridges that the
//! configurations of the clients start with it.

/// What marks that the arguments after it are of the CLI of the daemon.
const HEADLESS: &str = "--agenthub-headless";

/// The arguments for the daemon, or `None` when the app has to open. The marker is looked for
/// anywhere: before it come the program, the `entry.js` of the configurations written by 1.0.x or
/// the `-e <code> --` of an AppImage, none of which is run.
pub fn headless_arguments<T: AsRef<std::ffi::OsStr>>(arguments: &[T]) -> Option<&[T]> {
    let marker = arguments
        .iter()
        .position(|argument| argument.as_ref() == HEADLESS)?;
    Some(&arguments[marker + 1..])
}
