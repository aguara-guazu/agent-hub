//! Google, Notion, Slack and Jira.

pub mod google_auth;
pub mod google_setup;
pub mod http;
pub mod jira_settings;
mod operations;
mod routes;

use std::sync::Arc;

use hub_js::JsValue;

use crate::connectors::google_auth::GoogleAuth;
use crate::module::{Call, Module, Operation, Reply, Request, Response, Route};
use crate::store::Store;

/// The module of the connected sources.
#[derive(Clone)]
pub struct Connections {
    store: Store,
    google: Arc<GoogleAuth>,
}

impl Connections {
    pub fn new(store: Store, google: Arc<GoogleAuth>) -> Self {
        Self { store, google }
    }
}

impl Module for Connections {
    fn operations(&self) -> &'static [Operation] {
        operations::OPERATIONS
    }

    fn routes(&self) -> &'static [Route] {
        routes::ROUTES
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(self.run(call).await?) })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(self.route(route, request).await?) })
    }
}
