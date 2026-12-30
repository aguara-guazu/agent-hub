//! The texts of `upgrade-window.ts`, the window shown while the data of an earlier version is
//! converted.

use hub_contracts::core::UpgradeStatus;

pub const WINDOW_TITLE: &str = "Agent Hub";
pub const HEADING: &str = "Actualizando tus datos…";
pub const KEEP_OPEN: &str = "Dejá Agent Hub abierto mientras termina la actualización.";

fn duration(seconds: f64) -> String {
    let text = hub_js::format_number;
    if seconds < 60.0 {
        format!("{} s", text(seconds))
    } else {
        let minutes = (seconds / 60.0).floor();
        format!("{} min {} s", text(minutes), text(seconds % 60.0))
    }
}

/// Time gone and time left.
pub fn time_line(status: &UpgradeStatus) -> String {
    let left = status.remaining.map_or_else(
        || " · Calculando cuánto falta…".to_owned(),
        |remaining| format!(" · Faltan unos {}", duration(remaining)),
    );
    format!("Tiempo transcurrido {}{left}", duration(status.elapsed))
}

pub fn percent(status: &UpgradeStatus) -> String {
    format!("{}%", hub_js::format_number(status.progress))
}
