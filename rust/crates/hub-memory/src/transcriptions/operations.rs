//! The operations and routes of transcripts and of the files that are read with local models.

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::memory::id;
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{
    Schema, array, boolean, coerced_number, number, object as shape, one_of,
};
use hub_js::JsValue;
use hub_store::Transaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ai::{Infer, NATIVE_EMBEDDING_MODEL};
use crate::connectors::google_auth::GoogleAuth;
use crate::connectors::http::Web;
use crate::data::{js, object};
use crate::engines::{Engines, LocalModel};
use crate::error::Result;
use crate::module::{
    Access, Call, Job, JobEnd, JobFailure, JobRun, Module, Operation, Reply, Request, Response,
    Route,
};
use crate::projects::{listing, sources};
use crate::store::Store;
use crate::transcriptions::media::{self, Asked, MODELS};
use crate::transcriptions::recording::Recorder;
use crate::transcriptions::recordings::{self, RecordingSettings, SETTINGS_PATCH};
use crate::transcriptions::runtime::MediaEngines;
use crate::transcriptions::settings::{MEDIA, MediaSettings};
use crate::transcriptions::upcoming::Upcoming;
use crate::transcriptions::{MediaIndex, processing, voices};

static PROCESS_FILES: LazyLock<Schema> = LazyLock::new(|| {
    shape(vec![
        ("version_id", id().optional()),
        ("force", boolean().default(false)),
    ])
    .strict()
});
static TRANSCRIPT: LazyLock<Schema> = LazyLock::new(|| {
    shape(vec![
        ("entity_id", id()),
        ("version_id", id().optional()),
        ("person_id", id().optional()),
        ("project_id", id().optional()),
        ("limit", number().int().min(1).max(200).default(50)),
        ("offset", number().int().min(0).default(0)),
    ])
    .strict()
});
static ASSIGN_FRAGMENT: LazyLock<Schema> = LazyLock::new(|| {
    shape(vec![
        ("fragment_id", id()),
        ("project_ids", array(id()).max(100)),
        ("person_id", id().nullable().optional()),
    ])
    .strict()
});
static MODEL_ACTION: LazyLock<Schema> = LazyLock::new(|| {
    let models = &[
        "ocr",
        "decoder",
        "vision",
        "audio",
        "speech",
        "speech_small",
        "diarization",
    ];
    shape(vec![
        ("module", one_of(models)),
        ("action", one_of(&["install", "cancel"])),
    ])
    .strict()
});

const OPERATIONS: &[Operation] = &[
    Operation::write("process_files")
        .input(&PROCESS_FILES)
        .wakes_jobs(),
    Operation::read("transcript").input(&TRANSCRIPT).scoped(),
    Operation::write("assign_fragment")
        .input(&ASSIGN_FRAGMENT)
        .wakes_jobs(),
];

const ROUTES: &[Route] = &[
    Route::new("GET", "/api/memory/media", Access::Session),
    Route::new("PUT", "/api/memory/media", Access::Session),
    Route::new("POST", "/api/memory/media/:module/:action", Access::Session),
    Route::new("GET", "/api/memory/recordings", Access::Session),
    Route::new("POST", "/api/memory/recordings", Access::Session).body_limit(262_144),
    Route::new("GET", "/api/memory/recordings/upcoming", Access::Session),
    Route::new("GET", "/api/memory/recordings/settings", Access::Session),
    Route::new("PUT", "/api/memory/recordings/settings", Access::Session).body_limit(4096),
    Route::new("GET", "/api/memory/recordings/voices", Access::Session),
    Route::new(
        "POST",
        "/api/memory/recordings/:id/voices/:voice",
        Access::Session,
    )
    .body_limit(4096),
    Route::new(
        "DELETE",
        "/api/memory/recordings/:id/audio",
        Access::Session,
    ),
];

static VOICE: LazyLock<Schema> = LazyLock::new(|| {
    shape(vec![
        ("id", id()),
        ("voice", coerced_number().int().min(1).max(1000)),
    ])
    .strict()
});
static ONE_RECORDING: LazyLock<Schema> = LazyLock::new(|| shape(vec![("id", id())]).strict());

#[derive(Clone)]
pub struct Transcriptions {
    store: Store,
    engines: Arc<dyn Engines>,
    upcoming: Option<Arc<Upcoming>>,
    runtime: Option<Arc<dyn MediaEngines>>,
    naming: Option<Arc<dyn Infer>>,
}

#[derive(Deserialize)]
struct FilesInput {
    version_id: Option<String>,
    force: bool,
}

#[derive(Deserialize)]
struct TranscriptInput {
    entity_id: String,
    version_id: Option<String>,
    person_id: Option<String>,
    project_id: Option<String>,
    limit: i64,
    offset: i64,
}

#[derive(Deserialize)]
struct VoiceParams {
    id: String,
    voice: u32,
}

#[derive(Deserialize)]
struct Assignment {
    fragment_id: String,
    project_ids: Vec<String>,
}

fn typed<T: serde::de::DeserializeOwned>(input: &Value) -> Result<T, ContractError> {
    serde_json::from_value(input.clone()).map_err(|_| ContractError::internal())
}

impl Transcriptions {
    pub fn new(store: Store, engines: Arc<dyn Engines>) -> Self {
        Self {
            store,
            engines,
            upcoming: None,
            runtime: None,
            naming: None,
        }
    }

    /// Lets the queued files be read with the local models. Without it their jobs stay queued.
    pub fn running(mut self, runtime: Arc<dyn MediaEngines>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Proposes names for the voices of a recorded meeting with the model that extracts.
    pub fn naming(mut self, infer: Arc<dyn Infer>) -> Self {
        self.naming = Some(infer);
        self
    }

    /// Lets the next meetings be read from the calendars of the connected accounts.
    pub fn reading_calendars(mut self, google: Arc<GoogleAuth>, web: Arc<dyn Web>) -> Self {
        let upcoming = Upcoming::new(self.store.clone(), google, web);
        self.upcoming = Some(Arc::new(upcoming));
        self
    }

    /// The meetings to offer for recording, with the settings that decide how.
    async fn meetings(&self) -> Result<JsValue> {
        let settings = self.recording_settings().await?;
        let connections = self.store.context.switches.enabled(ModuleId::Connections);
        let none = || JsValue::Array(Vec::new());
        let (events, verified) = match &self.upcoming {
            Some(upcoming) if settings.enabled && connections => upcoming.list().await,
            _ => (none(), none()),
        };
        Ok(object([
            ("settings", settings.to_js()),
            ("events", events),
            ("verifiedCalendars", verified),
        ]))
    }

    /// Queues what [`media::queue`] finds due and tells everyone when there is something.
    async fn queue(&self, version: Option<String>, force: bool, automatic: bool) -> Result<usize> {
        let engines = self.engines.clone();
        let work = move |sql: &Transaction<'_>| {
            let asked = Asked {
                version: version.as_deref(),
                force,
                automatic,
            };
            media::queue(sql, &*engines, asked)
        };
        let queued = crate::sql::write(&self.store.context.db, work).await?;
        if queued > 0 {
            self.store.changed();
        }
        Ok(queued)
    }

    async fn run(&self, call: Call) -> Result<JsValue> {
        Ok(match call.operation.as_str() {
            "process_files" => {
                let input: FilesInput = typed(&call.input)?;
                let queued = self.queue(input.version_id, input.force, false).await?;
                object([("queued", js(queued))])
            }
            "transcript" => {
                let input: TranscriptInput = typed(&call.input)?;
                let scope = call.scope;
                let asked = listing::FragmentsInput {
                    version_id: input.version_id,
                    person_id: input.person_id,
                    project_id: input.project_id,
                    limit: Some(input.limit),
                    offset: Some(input.offset),
                };
                let entity = input.entity_id;
                self.store
                    .read(move |sql| listing::fragments(sql, &entity, &asked, &scope))
                    .await?
            }
            "assign_fragment" => {
                let input: Assignment = typed(&call.input)?;
                // Absent keeps the speaker and `null` removes it.
                let speaker = call.input.get("person_id");
                let speaker = speaker.map(|person| person.as_str().map(str::to_owned));
                let actor = call.caller.actor;
                self.store
                    .change(move |sql| {
                        let speaker = speaker.as_ref().map(Option::as_deref);
                        let (fragment, projects) = (&input.fragment_id, &input.project_ids);
                        sources::assign_fragment(sql, fragment, projects, speaker, &actor)
                    })
                    .await?
            }
            _ => return Err(ContractError::internal().into()),
        })
    }

    /// The settings as they were saved, next to the state of every model.
    fn answer(&self, settings: &MediaSettings) -> Response {
        let answer = object([
            ("settings", settings.to_js()),
            ("modules", media::status(&*self.engines)),
        ]);
        Response::json(200, answer)
    }

    /// The settings of the recordings as whoever captures has to apply them.
    async fn recording_settings(&self) -> Result<RecordingSettings> {
        let mut settings = self.store.read(RecordingSettings::load).await?;
        let switches = &self.store.context.switches;
        settings.enabled = settings.enabled && switches.enabled(ModuleId::Transcriptions);
        Ok(settings)
    }

    async fn recordings_route(&self, route: &'static Route, request: Request) -> Result<Response> {
        let body = request.body.as_ref().map(JsValue::to_serde);
        let id = request.param("id");
        Ok(match (route.method, route.path) {
            ("GET", "/api/memory/recordings") => {
                Response::json(200, self.store.read(recordings::list).await?)
            }
            ("POST", "/api/memory/recordings") => {
                Response::json(201, recordings::register(&self.store, body).await?)
            }
            ("GET", "/api/memory/recordings/upcoming") => {
                Response::json(200, self.meetings().await?)
            }
            ("GET", "/api/memory/recordings/settings") => {
                Response::json(200, self.recording_settings().await?.to_js())
            }
            ("PUT", "/api/memory/recordings/settings") => {
                let patch: Value = hub_contracts::parse(&SETTINGS_PATCH, body.as_ref())?;
                let save = move |sql: &Transaction<'_>| RecordingSettings::save(sql, &patch);
                Response::json(200, self.store.change(save).await?.to_js())
            }
            ("GET", "/api/memory/recordings/voices") => {
                let found = self.store.read(|sql| {
                    if !RecordingSettings::load(sql)?.enabled {
                        return Ok(object([("items", JsValue::Array(Vec::new()))]));
                    }
                    voices::pending(sql)
                });
                Response::json(200, found.await?)
            }
            ("POST", "/api/memory/recordings/:id/voices/:voice") => {
                let params = json!({ "id": id, "voice": request.param("voice") });
                let params: VoiceParams = hub_contracts::parse(&VOICE, Some(&params))?;
                let (id, voice) = (&params.id, params.voice);
                let decided = voices::decide(&self.store, id, voice, body.as_ref());
                Response::json(200, decided.await?)
            }
            ("DELETE", "/api/memory/recordings/:id/audio") => {
                let params = json!({ "id": id });
                ONE_RECORDING.parse(Some(&params))?;
                let id = id.unwrap_or_default();
                Response::json(200, recordings::delete_audio(&self.store, id).await?)
            }
            _ => return Err(ContractError::internal().into()),
        })
    }

    async fn route(&self, route: &'static Route, request: Request) -> Result<Response> {
        Ok(match (route.method, route.path) {
            ("GET", "/api/memory/media") => {
                let settings = self.store.read(MediaSettings::load).await?;
                self.answer(&settings)
            }
            ("PUT", "/api/memory/media") => {
                let body = request.body.as_ref().map(JsValue::to_serde);
                let settings: MediaSettings = hub_contracts::parse(&MEDIA, body.as_ref())?;
                let stored = hub_js::stringify(&settings.to_js());
                self.store
                    .change(move |sql| {
                        sql.query(
                            "INSERT INTO settings(key,value) VALUES('media',$1) ON CONFLICT(key) \
                             DO UPDATE SET value=excluded.value",
                            &[stored.into()],
                        )?;
                        Ok(())
                    })
                    .await?;
                // A model that is still downloading is skipped, so saving does not wait for it.
                self.queue(None, false, true).await?;
                self.answer(&settings)
            }
            ("POST", "/api/memory/media/:module/:action") => {
                let params = json!({
                    "module": request.param("module"),
                    "action": request.param("action"),
                });
                let params = MODEL_ACTION.parse(Some(&params))?;
                let named = params["module"].as_str().unwrap_or_default();
                let found = MODELS.iter().find(|(name, _)| *name == named);
                let model: LocalModel = found.ok_or_else(ContractError::internal)?.1;
                if params["action"] == "install" {
                    Response::json(202, self.engines.install(model)?)
                } else {
                    Response::json(200, self.engines.cancel(model).await?)
                }
            }
            _ => return self.recordings_route(route, request).await,
        })
    }
}

impl Module for Transcriptions {
    fn operations(&self) -> &'static [Operation] {
        OPERATIONS
    }

    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(self.run(call).await?) })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(self.route(route, request).await?) })
    }

    fn jobs(&self) -> &'static [&'static str] {
        match self.runtime {
            Some(_) => &["media", "recording"],
            None => &[],
        }
    }

    fn run_job<'a>(&'a self, job: &'a Job, run: &'a dyn JobRun) -> Reply<'a, JobEnd, JobFailure> {
        Box::pin(async move {
            let runtime = self
                .runtime
                .as_deref()
                .ok_or_else(ContractError::internal)?;
            let told = match job.kind.as_str() {
                "recording" => {
                    let recorder = Recorder {
                        store: &self.store,
                        engines: &*self.engines,
                        runtime,
                        infer: self.naming.as_deref(),
                        run,
                    };
                    recorder.process(job).await?
                }
                _ => processing::run(&self.store, &*self.engines, runtime, job, run).await?,
            };
            run.progress(told).await?;
            Ok(JobEnd::Completed)
        })
    }

    fn schedule_requires(&self) -> &'static [ModuleId] {
        &[ModuleId::Memory, ModuleId::Transcriptions]
    }

    fn schedule(&self) -> Reply<'_, Option<i64>> {
        Box::pin(async {
            self.queue(None, false, true).await?;
            Ok(recordings::schedule(&self.store).await?)
        })
    }
}

impl MediaIndex for Transcriptions {
    fn rebuild<'a>(&'a self, model: &'a str) -> Reply<'a, usize> {
        Box::pin(async move {
            if model != NATIVE_EMBEDDING_MODEL {
                return Ok(0);
            }
            let settings = self.store.read(MediaSettings::load).await?;
            if !settings.vision && !settings.audio {
                return Ok(0);
            }
            Ok(self.queue(None, true, false).await?)
        })
    }

    fn capabilities(&self, sql: &Transaction<'_>) -> Result<JsValue> {
        let local = object([
            ("process", js("memory_process_files")),
            ("settings", MediaSettings::load(sql)?.to_js()),
            (
                "pdf",
                js(json!({
                    "max_pages": 200,
                    "text": true,
                    "requires_module_download": false,
                    "page_preview": "memory_get_file con page",
                    "visual": "encoder visual opcional",
                })),
            ),
            ("max_duration_minutes", js(30)),
            ("video_frame_interval_seconds", js(5)),
            ("requires_module_download", js(true)),
            ("generated_content_requires_review", js(true)),
        ]);
        Ok(object([
            ("local_media", local),
            (
                "binary_search_with_enabled_modules",
                js(
                    "OCR, timestamped transcription and native visual/audio embeddings \
                    (EmbeddingGemma 2)",
                ),
            ),
        ]))
    }
}
