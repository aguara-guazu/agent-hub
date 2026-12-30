//! Local server of the hub (`packages/core`): who may use what, and the routes over HTTP.

pub mod catalog;
pub mod events;
mod hashing;
pub mod hub;
mod input;
mod ledger;
mod matrix;
mod migrations;
mod naming;
mod password;
pub mod policy;
mod restart;
pub mod routes;
pub mod session;
pub mod store;
mod unmanaged;
mod views;
mod zip;
