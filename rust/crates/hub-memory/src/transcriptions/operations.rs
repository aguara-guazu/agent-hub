//! The operations and routes of transcripts and of the files that are read with local models.

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, array, boolean, number, object as shape, one_of};
use hub_js::JsValue;
use hub_store::Transaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ai::NATIVE_EMBEDDING_MODEL;
use crate::data::{js, object};
use crate::engines::{Engines, LocalModel};
use crate::error::Result;
use crate::module::{Access, Call, Module, Operation, Reply, Request, Response, Route};
use crate::projects::{listing, sources};
use crate::store::Store;
use crate::transcriptions::MediaIndex;
use crate::transcriptions::media::{self, Asked, MODELS};
use crate::transcriptions::settings::{MEDIA, MediaSettings};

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
];

#[derive(Clone)]
pub struct Transcriptions {
    store: Store,
    engines: Arc<dyn Engines>,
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
struct Assignment {
    fragment_id: String,
    project_ids: Vec<String>,
}

fn typed<T: serde::de::DeserializeOwned>(input: &Value) -> Result<T, ContractError> {
    serde_json::from_value(input.clone()).map_err(|_| ContractError::internal())
}

impl Transcriptions {
    pub fn new(store: Store, engines: Arc<dyn Engines>) -> Self {
        Self { store, engines }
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
            _ => return Err(ContractError::internal().into()),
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
