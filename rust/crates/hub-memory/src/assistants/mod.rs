//! The resident assistants of the projects.

pub mod agenda;
pub mod cases;
pub mod clock;
pub mod context;
pub mod inbox;
pub mod portfolio;
pub mod settings;
pub mod slack;
pub mod teams;

/// `String.prototype.trim`.
fn trimmed(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}
