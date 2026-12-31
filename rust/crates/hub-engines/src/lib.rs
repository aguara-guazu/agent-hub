//! The engines that are programs or services of the person: Claude Code, Codex, Kiro CLI, OpenCode,
//! DeepSeek and Ollama. Each one is used with its own account, which nothing here reads.

mod answers;
mod failure;
mod folder;
mod host;
mod kiro_fleet;
mod models;
mod opencode;
mod person;
mod programs;
mod services;
mod team;
mod turns;

pub use self::opencode::OpenCode;
pub use self::person::Person;
pub use self::programs::{Key, Programs, Session};
pub use self::services::Services;
pub use self::team::TeamCatalog;
