//! What an AppImage adds to the environment so that this app finds the libraries of the image. The
//! programs of the person that are opened from here would load those instead of theirs.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

/// The image sets them without naming its folder. A program that kept `APPIMAGE` would take this app
/// for its own image.
const WITHOUT_FOLDER: [&str; 5] = ["GDK_BACKEND", "GTK_THEME", "APPIMAGE", "ARGV0", "OWD"];

/// Each variable to change, with what remains of it.
pub fn changes(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, Option<OsString>)> {
    let variables: Vec<(OsString, OsString)> = variables.into_iter().collect();
    let image = variables.iter().find(|(name, _)| name == "APPDIR");
    let Some(image) = image.and_then(|(_, folder)| folder.to_str()) else {
        return Vec::new();
    };
    let image = image.trim_end_matches('/');
    if image.is_empty() {
        return Vec::new();
    }
    let inside = |part: &str| {
        let rest = part.strip_prefix(image);
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    let change = |(name, value): &(OsString, OsString)| {
        if WITHOUT_FOLDER.iter().any(|known| name == known) {
            return Some((name.clone(), None));
        }
        let parts: Vec<&str> = value.to_str()?.split(':').collect();
        if !parts.iter().any(|part| inside(part)) {
            return None;
        }
        let rest = parts.into_iter();
        let rest: Vec<&str> = rest
            .filter(|part| !part.is_empty() && !inside(part))
            .collect();
        let rest = (!rest.is_empty()).then(|| rest.join(":").into());
        Some((name.clone(), rest))
    };
    variables.iter().filter_map(change).collect()
}

/// Has `command` start with the environment of the person.
pub fn clean(command: &mut Command) {
    if !cfg!(target_os = "linux") {
        return;
    }
    for (name, value) in changes(std::env::vars_os()) {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
}

/// The file to open to start this app again: inside the image it is gone when the app ends.
pub fn image() -> Option<OsString> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let executable = std::env::current_exe().ok()?;
    let folder = std::env::var_os("APPDIR")?;
    // The executable is told without links.
    let folder = std::fs::canonicalize(&folder).map_or(folder, OsString::from);
    image_of(&executable, folder, std::env::var_os("APPIMAGE")?)
}

/// The image that `executable` was started from: another one leaves the same variables to what is
/// opened from it.
pub fn image_of(executable: &Path, folder: OsString, image: OsString) -> Option<OsString> {
    let inside = !folder.is_empty() && executable.starts_with(folder);
    (inside && !image.is_empty()).then_some(image)
}
