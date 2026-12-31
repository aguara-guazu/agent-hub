//! The memory of this program: its modules, and what each one asks of the others.

use std::sync::Arc;

use hub_contracts::ContractError;
use hub_fleet::launch::Launcher;
use hub_js::JsValue;
use hub_js::zone::system_zone;
use hub_memory::agents::archive::Timing;
use hub_memory::agents::chat::Chat;
use hub_memory::agents::operations::Agents;
use hub_memory::agents::runtime::{Programs, Reach};
use hub_memory::agents::teams::service::{Fleet, Ground};
use hub_memory::agents::teams::{Catalog, Teams};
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
use hub_memory::schedules::activation::{Activations, Delegated};
use hub_memory::schedules::admin::{Admin, Zone};
use hub_memory::schedules::contract::Templates;
use hub_memory::schedules::daily::brief::DailyBrief;
use hub_memory::schedules::daily::close::DailyClose;
use hub_memory::schedules::daily::project::ProjectStatus;
use hub_memory::schedules::git::InstalledGit;
use hub_memory::schedules::operations::Schedules;
use hub_memory::schedules::ports::Processes;
use hub_memory::schedules::quota::ObservedQuota;
use hub_memory::schedules::runtime::{Ports, Runtime as Clock};
use hub_memory::schedules::synthesizer::EngineSynthesizer;
use hub_memory::schedules::templates::{CustomSynthesis, Reminder};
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
    /// Those of a previous start of the hub.
    pub processes: Arc<dyn Processes>,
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
    schedules: Arc<Schedules>,
}

impl Farewell for Others {
    fn before(&self, entity: &str) -> Reply<'_, ()> {
        let schedules = self
            .schedules
            .admin
            .before_project_delete(entity.to_owned());
        Box::pin(async { Ok(schedules.await?) })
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
    let transcriptions = transcriptions.naming(outside.infer.clone());
    let transcriptions = Arc::new(transcriptions.reading_calendars(google.clone(), web.clone()));
    let fleet = fleet(&chat, wiring, outside, &book);
    let (schedules, clock) = schedules(&chat, &fleet.teams(), store, outside, &book);
    // Whether a member goes on depends on what became of its process.
    let fleet = Arc::new(fleet.once(clock.settled()));
    let stops = Stops::new(chat.clone(), fleet.runtime().clone(), wiring);
    let allowed = book.clone();
    let reach = Reach {
        programs: outside.programs.clone(),
        workers: Some(fleet.teams().workers()),
        neighbours: Some(channels.clone()),
        allowed: Arc::new(move |agent: &str| allowed.offers(agent, &["chat_join", "chat_inbox"])),
    };
    let projects = Projects::new(
        store.clone(),
        Neighbors {
            farewell: Arc::new(Others {
                channels: channels.clone(),
                schedules: schedules.clone(),
            }),
            infer: outside.infer.clone(),
            media: transcriptions.clone(),
            tracking: Arc::new(Absent),
            agenda: schedules.clone(),
            forum: sharing.clone(),
            shift: sharing.clone(),
            jira: Jira {
                web: web.clone(),
                reader: upstream.clone(),
            },
        },
    );
    let mut modules: Vec<Arc<dyn Module>> = vec![
        Arc::new(Skills),
        Arc::new(projects),
        transcriptions,
        Arc::new(Connections::new(store.clone(), google, web.clone())),
        Arc::new(System::new(store.clone(), Some(stops.clone()))),
        sharing,
        channels,
    ];
    modules.extend(agents(chat, &fleet, reach, book));
    let rest: [Arc<dyn Module>; 3] = [stops, fleet, schedules];
    modules.extend(rest);
    modules
}

fn chat(store: &Store, book: &Book) -> Chat {
    let book = book.clone();
    let quotas = Arc::new(move |agent: &str| book.offers(agent, &["usage_status"]));
    Chat::new(store.clone(), Timing::default(), quotas)
}

fn fleet(chat: &Chat, wiring: &Wiring, outside: &Outside, book: &Book) -> Fleet {
    let switches = book.store.clone();
    let ground = Ground {
        launcher: outside.launcher.clone(),
        environment: std::env::vars_os().collect(),
        home: std::env::home_dir().unwrap_or_default(),
        directory: wiring.store.context.directory.clone(),
        programs: outside.programs.clone(),
        catalog: outside.catalog.clone(),
        priority: Arc::new(move || switches.on(PRIORITY)),
        residents: Some(Arc::new(AssistantResidents)),
    };
    Fleet::new(chat.clone(), wiring, ground)
}

/// What runs at its time and what the projects delegate, with its clock.
fn schedules(
    chat: &Chat,
    teams: &Teams,
    store: &Store,
    outside: &Outside,
    book: &Book,
) -> (Arc<Schedules>, Arc<Clock>) {
    let zone: Zone = Arc::new(|| system_zone().name().to_owned());
    let (git, teams) = (Arc::new(InstalledGit), Arc::new(teams.clone()));
    let settings = book.store.clone();
    let delegated = Delegated {
        store: store.clone(),
        git: git.clone(),
    };
    let templates: Arc<Templates> = Arc::new(vec![
        Arc::new(Reminder),
        Arc::new(CustomSynthesis {
            store: store.clone(),
        }),
        Arc::new(DailyBrief {
            store: store.clone(),
            zone: zone.clone(),
            effects: None,
            jira: None,
        }),
        Arc::new(DailyClose {
            store: store.clone(),
            zone: zone.clone(),
            automation: Some(Arc::new(delegated)),
            jira: None,
            workday_hours: Arc::new(move || Some(settings.workday_hours())),
        }),
        Arc::new(ProjectStatus {
            store: store.clone(),
            zone: zone.clone(),
        }),
    ]);
    let ports = Ports {
        effects: None,
        synthesizer: Some(Arc::new(EngineSynthesizer {
            store: store.clone(),
            infer: outside.infer.clone(),
        })),
        quota: Some(Arc::new(ObservedQuota {
            store: store.clone(),
        })),
        processes: outside.processes.clone(),
        teams: Some(teams.clone()),
        events: None,
        owner_id: book.owner.clone(),
    };
    let clock = Clock::new(store.clone(), templates.clone(), zone.clone(), ports);
    clock.follow(chat.changes());
    let admin = Admin {
        store: store.clone(),
        templates,
        effects: None,
        zone,
        waker: clock.clone(),
    };
    let activations = Activations {
        store: store.clone(),
        sessions: Arc::new(chat.clone()),
        teams: Some(teams),
        admin: admin.clone(),
        git,
    };
    let schedules = Schedules::new(admin, activations).running(clock.clone());
    (Arc::new(schedules), clock)
}

fn agents(chat: Chat, fleet: &Fleet, reach: Reach, book: Book) -> [Arc<dyn Module>; 2] {
    let (book, teams) = (Arc::new(book), fleet.teams());
    [
        Arc::new(Usage::new(chat.clone(), book.clone(), teams.clone())),
        Arc::new(Agents::new(chat, reach, book, teams)),
    ]
}

pub fn memory(config: Config, outside: Outside, upstream: Arc<Upstream>) -> Memory {
    let redirect_url = config.google_redirect_url.clone();
    Memory::new(config, move |wiring| {
        modules(wiring, &outside, &upstream, &redirect_url)
    })
}
