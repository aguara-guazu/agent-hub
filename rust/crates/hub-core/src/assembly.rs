//! The memory of this program: its modules, and what each one asks of the others.

use std::sync::Arc;

use hub_contracts::ContractError;
use hub_fleet::launch::Launcher;
use hub_js::JsValue;
use hub_memory::agents::archive::Timing;
use hub_memory::agents::chat::Chat;
use hub_memory::agents::operations::Agents;
use hub_memory::agents::runtime::{Programs, Reach};
use hub_memory::agents::teams::Catalog;
use hub_memory::agents::teams::service::{Fleet, Ground};
use hub_memory::agents::usage::Usage;
use hub_memory::ai::{AiConfig, Embeddings, Extracted, Extraction, Infer, PdfPage};
use hub_memory::assistants::teams::AssistantResidents;
use hub_memory::connectors::Connections;
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::Web;
use hub_memory::data::{js, object};
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::error::Result;
use hub_memory::interhub::Interhub;
use hub_memory::projects::deletion::Farewell;
use hub_memory::projects::operations::{Neighbors, Projects, Tracking};
use hub_memory::projects::tasks::jira::Jira;
use hub_memory::schedules::Agenda;
use hub_memory::service::{Config, Memory, Wiring};
use hub_memory::sharing::operations::Sharing;
use hub_memory::skills::Skills;
use hub_memory::stop::Stops;
use hub_memory::store::Store;
use hub_memory::system::System;
use hub_memory::transcriptions::operations::Transcriptions;
use hub_memory::{Cancel, JobFailure, Module, Reply};
use hub_store::Transaction;

use crate::companions::Book;
use crate::store::PRIORITY;
use crate::upstream::Upstream;

/// What the memory uses of the computer and of the network.
#[derive(Clone)]
pub struct Outside {
    pub infer: Arc<dyn Infer>,
    pub web: Arc<dyn Web>,
    /// The ones of the agents that the person opened.
    pub programs: Arc<dyn Programs>,
    /// The programs and models with which a team can be made.
    pub catalog: Arc<dyn Catalog>,
    /// What starts the process that holds each worker.
    pub launcher: Launcher,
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

/// What else knows of a project that is deleted.
struct Others {
    channels: Arc<Interhub>,
}

impl Farewell for Others {
    fn before(&self, _: &str) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn release(&self, sql: &Transaction<'_>, project: &str) -> Result<()> {
        self.channels.release_project(sql, project)
    }
}

impl Catalog for Absent {
    fn view(&self) -> Reply<'_, JsValue> {
        Box::pin(async { absent() })
    }
    fn validate<'a>(&'a self, _: &'a str, _: &'a str, _: Option<&'a str>) -> Reply<'a, JsValue> {
        Box::pin(async { absent() })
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

fn modules(
    wiring: &Wiring,
    outside: &Outside,
    upstream: &Arc<Upstream>,
    redirect_url: &str,
) -> Vec<Arc<dyn Module>> {
    let (store, web) = (&wiring.store, &outside.web);
    let book = Book {
        store: upstream.switches().clone(),
        owner: upstream.owner().to_owned(),
    };
    let chat = chat(store, &book);
    let channels = Interhub::new(store.clone(), chat.clone());
    let changes = wiring.sharing.clone();
    let sharing = Sharing::connected(store.clone(), changes, Some(channels.clone()));
    if let Some(network) = sharing.network() {
        channels.attach(network.clone());
    }
    let sharing = Arc::new(sharing);
    let google = Arc::new(GoogleAuth::new(
        store.context.vault.clone(),
        web.clone(),
        store.context.clock.clone(),
        redirect_url.to_owned(),
    ));
    // Without the local models every media file and recording stays queued.
    let transcriptions = Transcriptions::new(store.clone(), Arc::new(Absent));
    let transcriptions = Arc::new(transcriptions.reading_calendars(google.clone(), web.clone()));
    let projects = Projects::new(
        store.clone(),
        Neighbors {
            farewell: Arc::new(Others {
                channels: channels.clone(),
            }),
            infer: outside.infer.clone(),
            media: transcriptions.clone(),
            tracking: Arc::new(Absent),
            agenda: Arc::new(Absent),
            forum: sharing.clone(),
            shift: sharing.clone(),
            jira: Jira {
                web: web.clone(),
                reader: upstream.clone(),
            },
        },
    );
    let (stops, agents) = agents(chat, channels.clone(), wiring, outside, book);
    let mut modules: Vec<Arc<dyn Module>> = vec![
        Arc::new(Skills),
        Arc::new(projects),
        transcriptions,
        Arc::new(Connections::new(store.clone(), google, web.clone())),
        Arc::new(System::new(store.clone(), Some(stops))),
        sharing,
        channels,
    ];
    modules.extend(agents);
    modules
}

fn chat(store: &Store, book: &Book) -> Chat {
    let book = book.clone();
    let quotas = Arc::new(move |agent: &str| book.offers(agent, &["usage_status"]));
    Chat::new(store.clone(), Timing::default(), quotas)
}

fn agents(
    chat: Chat,
    channels: Arc<Interhub>,
    wiring: &Wiring,
    outside: &Outside,
    book: Book,
) -> (Arc<Stops>, [Arc<dyn Module>; 4]) {
    let (allowed, switches) = (book.clone(), book.store.clone());
    let fleet = Ground {
        launcher: outside.launcher.clone(),
        environment: std::env::vars_os().collect(),
        home: std::env::home_dir().unwrap_or_default(),
        directory: wiring.store.context.directory.clone(),
        programs: outside.programs.clone(),
        catalog: outside.catalog.clone(),
        priority: Arc::new(move || switches.on(PRIORITY)),
        residents: Some(Arc::new(AssistantResidents)),
    };
    let fleet = Fleet::new(chat.clone(), wiring, fleet);
    let teams = fleet.teams();
    let reach = Reach {
        programs: outside.programs.clone(),
        workers: Some(teams.workers()),
        neighbours: Some(channels),
        allowed: Arc::new(move |agent: &str| allowed.offers(agent, &["chat_join", "chat_inbox"])),
    };
    let book = Arc::new(book);
    let stops = Stops::new(chat.clone(), fleet.runtime().clone(), wiring);
    let modules: [Arc<dyn Module>; 4] = [
        Arc::new(Usage::new(chat.clone(), book.clone(), teams.clone())),
        Arc::new(Agents::new(chat, reach, book, teams)),
        stops.clone(),
        Arc::new(fleet),
    ];
    (stops, modules)
}

pub fn memory(config: Config, outside: Outside, upstream: Arc<Upstream>) -> Memory {
    let redirect_url = config.google_redirect_url.clone();
    Memory::new(config, move |wiring| {
        modules(wiring, &outside, &upstream, &redirect_url)
    })
}
