//! `packages/memory/src/interhub`: channels whose members are leaders of agents on other hubs.

mod chat;
mod network;
mod projects;
mod replica;
mod services;
mod transport;

pub use network::ROLES;
pub use services::Caller;
pub use transport::Interhub;
