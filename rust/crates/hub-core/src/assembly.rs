//! The memory of this program: its modules, and what each one asks of the others.

use std::sync::Arc;

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::ai::{AiConfig, Embeddings, Extracted, Extraction, Infer, PdfPage};
use hub_memory::connectors::Connections;
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::Web;
use hub_memory::data::{js, object};
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::error::Result;
use hub_memory::projects::deletion::Farewell;
use hub_memory::projects::operations::{Neighbors, Projects, Tracking};
use hub_memory::projects::tasks::jira::{Jira, JiraPages, JiraReader, JiraRequest};
use hub_memory::schedules::Agenda;
use hub_memory::service::{Config, Memory, Wiring};
use hub_memory::sharing::operations::Sharing;
use hub_memory::skills::Skills;
use hub_memory::system::System;
use hub_memory::transcriptions::MediaIndex;
use hub_memory::{Cancel, JobFailure, Module, Reply};
use hub_store::Transaction;

/// What the memory uses of the computer and of the network.
#[derive(Clone)]
pub struct Outside {
    pub infer: Arc<dyn Infer>,
    pub web: Arc<dyn Web>,
}

/// In the place of the modules that are not here yet.
pub struct Absent;

fn absent<T>() -> Result<T, ContractError> {
    Err(ContractError::new(503, "Todavía no está en esta versión"))
}

impl Infer for Absent {
    fn embed<'a>(
        &'a self,
        _: &'a AiConfig,
        _: Vec<String>,
        _: bool,
        _: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
    fn extract<'a>(
        &'a self,
        _: &'a AiConfig,
        _: &'a Extraction,
        _: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
    fn pdf_page<'a>(&'a self, _: Vec<u8>, _: u32, _: &'a Cancel) -> Reply<'a, PdfPage> {
        Box::pin(async { absent() })
    }
}

impl Engines for Absent {
    fn model(&self, _: LocalModel) -> JsValue {
        object([("state", js("missing"))])
    }
    fn install(&self, _: LocalModel) -> Result<JsValue, ContractError> {
        absent()
    }
    fn cancel(&self, _: LocalModel) -> Reply<'_, JsValue> {
        Box::pin(async { absent() })
    }
    fn program<'a>(&'a self, _: Program, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { absent() })
    }
    fn test<'a>(&'a self, _: Program, _: &'a str, _: &'a str, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { absent() })
    }
    fn ollama<'a>(&'a self, _: &'a str, _: &'a Cancel) -> Reply<'a, Vec<OllamaModel>> {
        Box::pin(async { absent() })
    }
    fn preferred(&self) -> &'static str {
        "none"
    }
}

impl Farewell for Absent {
    fn before(&self, _: &str) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn release(&self, _: &Transaction<'_>, _: &str) -> Result<()> {
        Ok(())
    }
}

impl MediaIndex for Absent {
    fn rebuild<'a>(&'a self, _: &'a str) -> Reply<'a, usize> {
        Box::pin(async { Ok(0) })
    }
    fn capabilities(&self, _: &Transaction<'_>) -> Result<JsValue> {
        Ok(JsValue::Object(Vec::new()))
    }
}

impl Tracking for Absent {
    fn changed<'a>(&'a self, _: &'a str) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl Agenda for Absent {
    fn attention(&self, _: &Transaction<'_>, _: Option<&str>) -> Result<Option<JsValue>> {
        Ok(None)
    }
}

impl JiraReader for Absent {
    fn read<'a>(&'a self, _: JiraRequest, _: &'a dyn JiraPages) -> Reply<'a, (), JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
}

fn modules(wiring: &Wiring, outside: &Outside, redirect_url: &str) -> Vec<Arc<dyn Module>> {
    let (store, web) = (&wiring.store, &outside.web);
    let sharing = Arc::new(Sharing::new(store.clone()));
    let google = Arc::new(GoogleAuth::new(
        store.context.vault.clone(),
        web.clone(),
        store.context.clock.clone(),
        redirect_url.to_owned(),
    ));
    let projects = Projects::new(
        store.clone(),
        Neighbors {
            farewell: Arc::new(Absent),
            infer: outside.infer.clone(),
            media: Arc::new(Absent),
            tracking: Arc::new(Absent),
            agenda: Arc::new(Absent),
            forum: sharing.clone(),
            shift: sharing.clone(),
            jira: Jira {
                web: web.clone(),
                reader: Arc::new(Absent),
            },
        },
    );
    vec![
        Arc::new(Skills),
        Arc::new(projects),
        Arc::new(Connections::new(store.clone(), google, web.clone())),
        Arc::new(System::new(store.clone(), None)),
        sharing,
    ]
}

pub fn memory(config: Config, outside: Outside) -> Memory {
    let redirect_url = config.google_redirect_url.clone();
    Memory::new(config, move |wiring| {
        modules(wiring, &outside, &redirect_url)
    })
}
