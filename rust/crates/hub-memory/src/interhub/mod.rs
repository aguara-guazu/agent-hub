//! `packages/memory/src/interhub`: channels whose members are leaders of agents on other hubs.

mod chat;
mod network;
mod projects;
mod replica;
mod routes;
mod services;
mod tools;
mod transport;

pub use network::ROLES;
pub use services::Caller;
pub use transport::Interhub;
