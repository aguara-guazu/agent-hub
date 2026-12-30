//! Local server of the hub (`packages/core`): who may use what, and the routes over HTTP.

pub mod assembly;
pub mod catalog;
pub mod companions;
pub mod events;
mod hashing;
pub mod hub;
mod input;
mod jira_reader;
mod jira_server;
mod ledger;
mod matrix;
mod migrations;
mod naming;
mod password;
pub mod policy;
mod restart;
pub mod routes;
pub mod server;
pub mod session;
pub mod start;
pub mod store;
mod unmanaged;
pub mod upgrade;
pub mod upstream;
mod views;
pub mod web;
mod zip;
