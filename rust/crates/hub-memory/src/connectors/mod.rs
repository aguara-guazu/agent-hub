//! Google, Notion, Slack and Jira.

pub mod calendar_window;
pub mod email_html;
pub(crate) mod gmail;
pub mod gmail_send;
mod google;
pub mod google_auth;
mod google_document;
mod google_people;
pub mod google_setup;
pub mod http;
mod jira;
pub mod jira_settings;
mod jobs;
mod mail_text;
mod notion;
mod operations;
mod routes;
mod slack;
mod values;

use std::sync::Arc;

use hub_js::JsValue;

use crate::connectors::google_auth::GoogleAuth;
use crate::connectors::http::Web;
use crate::module::{
    Call, Job, JobEnd, JobFailure, JobRun, Module, Operation, Reply, Request, Response, Route,
};
use crate::store::Store;

/// The module of the connected sources.
#[derive(Clone)]
pub struct Connections {
    store: Store,
    google: Arc<GoogleAuth>,
    web: Arc<dyn Web>,
}

impl Connections {
    pub fn new(store: Store, google: Arc<GoogleAuth>, web: Arc<dyn Web>) -> Self {
        Self { store, google, web }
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

    fn jobs(&self) -> &'static [&'static str] {
        jobs::KINDS
    }

    fn run_job<'a>(&'a self, job: &'a Job, run: &'a dyn JobRun) -> Reply<'a, JobEnd, JobFailure> {
        Box::pin(async move {
            self.run_import(job, run).await?;
            Ok(JobEnd::Completed)
        })
    }

    fn schedule(&self) -> Reply<'_, Option<i64>> {
        Box::pin(async { Ok(self.schedule_imports().await?) })
    }
}
