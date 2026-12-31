//! The memory of this program: its modules, and what each one asks of the others.

use std::ffi::OsString;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_engines::{Programs as Readers, Session};
use hub_fleet::launch::Launcher;
use hub_fleet::login::Source;
use hub_js::JsValue;
use hub_js::zone::system_zone;
use hub_memory::agents::archive::Timing;
use hub_memory::agents::chat::Chat;
use hub_memory::agents::operations::Agents;
use hub_memory::agents::runtime::{Programs, Reach};
use hub_memory::agents::teams::service::{Fleet, Ground};
use hub_memory::agents::teams::{Catalog, Teams};
use hub_memory::agents::usage::Usage;
use hub_memory::ai::{AiConfig, Embeddings, Extracted, Extraction, Infer, PdfPage, QueryVectors};
use hub_memory::assistants::cli_terminal::CliTerminal;
use hub_memory::assistants::close_shadow::CloseSources;
use hub_memory::assistants::module::{Assistants, Surroundings};
use hub_memory::assistants::portfolio::Origins;
use hub_memory::assistants::ports::Caffeinate;
use hub_memory::assistants::project_model::ProjectModel;
use hub_memory::assistants::resident_teams::{Reached, ResidentGrants};
use hub_memory::assistants::sessions::{self, AssistantSessions, ClaudeSession};
use hub_memory::assistants::signals::InstalledGh;
use hub_memory::assistants::teams::AssistantResidents;
use hub_memory::connectors::Connections;
use hub_memory::connectors::calendar_window::CalendarAvailability;
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::Web;
use hub_memory::data::{js, object};
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::error::Result;
use hub_memory::interhub::Interhub;
use hub_memory::projects::deletion::Farewell;
use hub_memory::projects::operations::{Neighbors, Projects};
use hub_memory::projects::tasks::jira::Jira;
use hub_memory::schedules::activation::{Activations, Delegated};
use hub_memory::schedules::admin::{Admin, Zone};
use hub_memory::schedules::contract::{Effects, Templates};
use hub_memory::schedules::daily::JiraGuard;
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
use hub_memory::transcriptions::runtime::MediaEngines;
use hub_memory::{Cancel, JobFailure, Module, Reply};
use hub_store::Transaction;

use crate::assistant_reads::AssistantReadTools;
use crate::companions::Book;
use crate::effects::jira_guard::Guard;
use crate::effects::wiring::CoreEffects;
use crate::store::PRIORITY;
use crate::team_client;
use crate::upstream::Upstream;

/// What the memory uses of the computer and of the network.
#[derive(Clone)]
pub struct Outside {
    pub infer: Arc<dyn Infer>,
    /// The ones of the files. Without them every file and recording stays queued.
    pub media: Option<Arc<dyn MediaEngines>>,
    pub web: Arc<dyn Web>,
    /// The ones of the agents that the person opened.
    pub programs: Arc<dyn Programs>,
    /// Those of a previous start of the hub.
    pub processes: Arc<dyn Processes>,
    /// The programs and models with which a team can be made.
    pub catalog: Arc<dyn Catalog>,
    /// What starts the process that holds each worker.
    pub launcher: Launcher,
    /// The command that starts each turn of an assistant.
    pub turns: Vec<OsString>,
    /// The ones that read the sources with the accounts of the person.
    pub readers: Option<Arc<Readers>>,
}

/// Where this program attends.
#[derive(Clone)]
pub struct Here {
    pub hostname: String,
    /// The address the clients have for this hub.
    pub base_url: String,
    /// The loopback address it listens on now.
    pub origin: Arc<dyn Fn() -> String + Send + Sync>,
    pub program: PathBuf,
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
    fn unload(&self, _: LocalModel) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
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

/// What the turns of the assistants tell of the session of Claude Code.
struct ClaudeOfTurns(Arc<hub_memory::agents::teams::runtime::Runtime>);

impl ClaudeSession for ClaudeOfTurns {
    fn required(&self) {
        self.0.login.required_by_assistant();
    }
    fn working(&self) -> Reply<'_, (), hub_memory::Error> {
        Box::pin(async {
            self.0.login.works(Source::Assistant).await;
            Ok(())
        })
    }
}

/// The same of the ones that read the sources.
struct ClaudeOfReaders(Arc<hub_memory::agents::teams::runtime::Runtime>);

impl Session for ClaudeOfReaders {
    fn required(&self) {
        self.0.login.required_by_processing();
    }
    fn working(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.0.login.works(Source::Processing))
    }
}

fn modules(
    wiring: &Wiring,
    (outside, engines): (&Outside, &Arc<dyn Engines>),
    upstream: &Arc<Upstream>,
    redirect_url: &str,
    here: &Here,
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
    let transcriptions = Transcriptions::new(store.clone(), engines.clone());
    let transcriptions = match &outside.media {
        Some(media) => transcriptions.running(media.clone()),
        None => transcriptions,
    };
    let transcriptions = transcriptions.naming(outside.infer.clone());
    let transcriptions = Arc::new(transcriptions.reading_calendars(google.clone(), web.clone()));
    let fleet = fleet(&chat, wiring, outside, &book);
    if let Some(readers) = &outside.readers {
        readers.follow(Arc::new(ClaudeOfReaders(fleet.runtime().clone())));
    }
    let jira: Arc<dyn JiraGuard> = Arc::new(Guard::new(upstream.clone()));
    let effects = Arc::new(CoreEffects::connected(
        store.clone(),
        upstream.clone(),
        google.clone(),
        web.clone(),
    ));
    let around_schedules = (&book, &jira, &effects);
    let (schedules, clock) = schedules(&chat, &fleet.teams(), wiring, outside, around_schedules);
    let kicked = Arc::downgrade(&clock);
    effects.on_approved(move || {
        if let Some(clock) = kicked.upgrade() {
            clock.kick_actions();
        }
    });
    let calendars = Arc::new(CalendarAvailability::new(
        store.clone(),
        google.clone(),
        web.clone(),
    ));
    let around = Around {
        calendars,
        upstream: upstream.clone(),
        here: here.clone(),
        jira,
    };
    let (assistants, grants) = assistants(&fleet, wiring, outside, around);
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
            tracking: Arc::new(assistants.clone()),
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
        // They leave before the teams and the memory they use.
        Arc::new(assistants),
        Arc::new(grants),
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
    wiring: &Wiring,
    outside: &Outside,
    (book, jira, effects): (&Book, &Arc<dyn JiraGuard>, &Arc<CoreEffects>),
) -> (Arc<Schedules>, Arc<Clock>) {
    let store = &wiring.store;
    let zone: Zone = Arc::new(|| system_zone().name().to_owned());
    let (git, teams) = (Arc::new(InstalledGit), Arc::new(teams.clone()));
    let settings = book.store.clone();
    let sending: Arc<dyn Effects> = effects.clone();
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
            effects: Some(sending.clone()),
            jira: Some(jira.clone()),
        }),
        Arc::new(DailyClose {
            store: store.clone(),
            zone: zone.clone(),
            automation: Some(Arc::new(delegated)),
            jira: Some(jira.clone()),
            workday_hours: Arc::new(move || Some(settings.workday_hours())),
        }),
        Arc::new(ProjectStatus {
            store: store.clone(),
            zone: zone.clone(),
        }),
    ]);
    let ports = Ports {
        effects: Some(sending.clone()),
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
        admission: Some(wiring.admission.clone()),
        owner_id: book.owner.clone(),
    };
    let clock = Clock::new(store.clone(), templates.clone(), zone.clone(), ports);
    clock.follow(chat.changes());
    let admin = Admin {
        store: store.clone(),
        templates,
        effects: Some(sending.clone()),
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
    let schedules = Schedules::new(admin, activations)
        .running(clock.clone())
        .deciding(effects.clone());
    (Arc::new(schedules), clock)
}

/// What the assistants read of the accounts of the person, and how their turns reach this hub.
struct Around {
    calendars: Arc<CalendarAvailability>,
    upstream: Arc<Upstream>,
    here: Here,
    jira: Arc<dyn JiraGuard>,
}

fn assistants(
    fleet: &Fleet,
    wiring: &Wiring,
    outside: &Outside,
    around: Around,
) -> (Assistants, ResidentGrants) {
    let Around {
        calendars,
        upstream,
        here,
        jira,
    } = around;
    let store = &wiring.store;
    let terminal = CliTerminal {
        host: outside.turns.clone(),
        home: std::env::home_dir().unwrap_or_default(),
        environment: None,
    };
    let reached = Reached {
        origin: here.origin,
        program: here.program,
        command: team_client::COMMAND,
    };
    let grants = ResidentGrants::new(
        store.clone(),
        wiring.admission.clone(),
        Arc::new(fleet.teams()),
        reached,
    );
    let read_tools = AssistantReadTools {
        store: upstream.switches().clone(),
        owner: upstream.owner().to_owned(),
        hostname: here.hostname,
        base_url: here.base_url,
    };
    let ports = sessions::Ports {
        teams: Some(Arc::new(grants.clone())),
        read_tools: Some(Arc::new(read_tools)),
        claude: Some(Arc::new(ClaudeOfTurns(fleet.runtime().clone()))),
    };
    let sessions = AssistantSessions::new(store.clone(), Arc::new(terminal), ports);
    let (switches, admission) = (store.context.switches.clone(), wiring.admission.clone());
    let allowed = Arc::new(move || {
        let on = |module| switches.enabled(module);
        on(ModuleId::Assistants) && on(ModuleId::Memory) && !admission.is_closed()
    });
    let model = ProjectModel::new(store.clone(), outside.infer.clone(), sessions, allowed);
    let model = Arc::new(model);
    let git = Arc::new(InstalledGit);
    let zone: Zone = Arc::new(|| system_zone().name().to_owned());
    let delegated = Delegated {
        store: store.clone(),
        git: git.clone(),
    };
    let surroundings = Surroundings {
        model: model.clone(),
        gaps: model,
        web: outside.web.clone(),
        queries: Arc::new(QueryVectors::new(outside.infer.clone())),
        jira_reader: Some(upstream.clone()),
        notion: Some(upstream),
        calendar: Some(calendars),
        gh: Arc::new(InstalledGh),
        origins: Origins::new(git, store.context.clock.clone()),
        wake: Arc::new(Caffeinate::system()),
        teams: Arc::new(grants.clone()),
        close: CloseSources {
            store: store.clone(),
            zone,
            automation: Some(Arc::new(delegated)),
            jira: Some(jira),
        },
    };
    (
        Assistants::new(store.clone(), wiring.admission.clone(), surroundings),
        grants,
    )
}

fn agents(chat: Chat, fleet: &Fleet, reach: Reach, book: Book) -> [Arc<dyn Module>; 2] {
    let (book, teams) = (Arc::new(book), fleet.teams());
    [
        Arc::new(Usage::new(chat.clone(), book.clone(), teams.clone())),
        Arc::new(Agents::new(chat, reach, book, teams)),
    ]
}

pub fn memory(config: Config, outside: Outside, upstream: Arc<Upstream>, here: Here) -> Memory {
    let engines = config.engines.clone();
    let redirect_url = config.google_redirect_url.clone();
    Memory::new(config, move |wiring| {
        modules(
            wiring,
            (&outside, &engines),
            &upstream,
            &redirect_url,
            &here,
        )
    })
}
