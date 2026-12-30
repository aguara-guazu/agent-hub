//! The engines the person chooses, their credentials, and the models that are prepared for them
//! without anybody asking.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::modules::ModuleId;
use hub_contracts::schema::{Schema, boolean, object, one_of, string};
use hub_js::{JsValue, iso_string, stringify};
use hub_store::{Param, Secret, Transaction};
use regress::Regex;
use serde_json::Value;

use crate::ai::{AiConfig, NATIVE_EMBEDDING_MODEL, local_url};
use crate::cancel::Cancel;
use crate::clis::Cli;
use crate::data::{Data, js, object as value, same, string as string_of, truthy};
use crate::engines::{Engines, LocalModel, OllamaModel, Program};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::module::{Access, Body, Call, Module, Reply, Request, Response, Route};
use crate::sql::{one, read, text, write};
use crate::store::Store;
use crate::transcriptions::settings::MediaSettings;

const AI: &str = "/api/memory/ai";
const KIRO: &str = "/api/memory/credentials/kiro";
const DEEPSEEK: &str = "/api/memory/credentials/deepseek";
const PROVIDER: &str = "/api/memory/defaults/provider";
const NATIVE: &str = "/api/memory/embeddings/native";
const INSTALL: &str = "/api/memory/embeddings/native/install";
const CANCEL: &str = "/api/memory/embeddings/native/cancel";
const OPENCODE: &str = "/api/memory/opencode";
const OPENCODE_TEST: &str = "/api/memory/opencode/test";
const CLI: &str = "/api/memory/extraction-cli/:provider";
const CLI_TEST: &str = "/api/memory/extraction-cli/:provider/test";

const ROUTES: &[Route] = &[
    Route::new("PUT", AI, Access::Session),
    Route::new("GET", KIRO, Access::Session),
    Route::new("DELETE", KIRO, Access::Session),
    Route::new("PUT", KIRO, Access::Session),
    Route::new("PUT", DEEPSEEK, Access::Session),
    Route::new("POST", PROVIDER, Access::Session),
    Route::new("GET", NATIVE, Access::Session),
    Route::new("POST", INSTALL, Access::Session),
    Route::new("POST", CANCEL, Access::Session),
    Route::new("GET", OPENCODE, Access::Session),
    Route::new("POST", OPENCODE_TEST, Access::Session),
    Route::new("GET", CLI, Access::Session),
    Route::new("POST", CLI_TEST, Access::Session),
];

/// Until looking again whether something has to be prepared.
const PERIOD: Duration = Duration::from_secs(5);
/// For an Ollama that is starting.
const OLLAMA: Duration = Duration::from_secs(3);
/// What was prepared, and with what result.
const SETUP: &str = "ai_defaults";

const CLIS: &[&str] = &["claude_code", "codex_cli", "kiro"];

fn effort() -> Schema {
    string().max(80).regex(r"^[a-zA-Z0-9_-]*$").default("")
}

static OPENCODE_MODEL: LazyLock<Schema> = LazyLock::new(|| string().regex(r"^[^/\s]+\/\S+$"));
static CLI_MODEL: LazyLock<Schema> =
    LazyLock::new(|| string().regex(r"^(?!-)[^\s\x00-\x1f\x7f]{1,200}$"));
static SOMETHING: LazyLock<Schema> = LazyLock::new(|| string().trim().min(1));

static CONFIG: LazyLock<Schema> = LazyLock::new(|| {
    let engines = &[
        "disabled",
        "deepseek",
        "ollama",
        "opencode",
        "claude_code",
        "codex_cli",
        "kiro",
    ];
    /// Whether the model may stay as it is: nobody uses it until the person chooses one.
    fn unused(config: &Value) -> bool {
        config["extraction_model"] == "" && config["remote_processing_enabled"] == false
    }
    fn fits(config: &Value, model: &Schema) -> bool {
        unused(config) || model.parse(config.get("extraction_model")).is_ok()
    }
    object(vec![
        ("extraction", one_of(engines)),
        ("extraction_model", string().max(200)),
        ("extraction_reasoning_effort", effort()),
        ("embeddings_enabled", boolean()),
        ("embedding_model", string().min(1).max(200)),
        ("ollama_url", string().url()),
        ("remote_processing_enabled", boolean()),
        ("identity_auto_merge", boolean().default(true)),
        ("project_auto_assign", boolean().default(true)),
    ])
    .strict()
    .refine_at(
        "extraction_model",
        |config| Ok(config["extraction"] != "opencode" || fits(config, &OPENCODE_MODEL)),
        "Elegí un modelo de OpenCode con formato proveedor/modelo",
    )
    .refine_at(
        "extraction_model",
        |config| {
            let cli = CLIS.iter().any(|cli| config["extraction"] == *cli);
            Ok(!cli || fits(config, &CLI_MODEL))
        },
        "Elegí un nombre de modelo válido para la CLI",
    )
    .refine_at(
        "extraction_model",
        |config| {
            let off = config["extraction"] == "disabled";
            let local = config["remote_processing_enabled"] == false;
            Ok(off || local || SOMETHING.parse(config.get("extraction_model")).is_ok())
        },
        "Elegí un modelo antes de habilitar el procesamiento",
    )
});
static KIRO_KEY: LazyLock<Schema> = LazyLock::new(|| {
    let key = string().trim().min(1).max(4000);
    let key = key.regex(r"^[^\s\x00-\x1f\x7f]+$");
    object(vec![("api_key", key)]).strict()
});
static DEEPSEEK_KEY: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("api_key", string().min(1).max(2000))]).strict());
static OPENCODE_CHECK: LazyLock<Schema> = LazyLock::new(|| {
    let model = string().min(1).max(200).regex(r"^[^/\s]+\/\S+$");
    object(vec![("model", model), ("reasoning_effort", effort())]).strict()
});
static CLI_CHECK: LazyLock<Schema> = LazyLock::new(|| {
    let model = string().refine(|model| Ok(CLI_MODEL.parse(Some(model)).is_ok()));
    object(vec![("model", model), ("reasoning_effort", effort())]).strict()
});
static CLI_NAME: LazyLock<Schema> = LazyLock::new(|| object(vec![("provider", one_of(CLIS))]));
/// The ones that only give vectors.
static NOT_A_WRITER: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags("embed|bert", "i").ok());

fn stored(sql: &Transaction<'_>, key: &str) -> Result<Option<JsValue>> {
    let query = "SELECT value FROM settings WHERE key=$1";
    let row = one(sql, query, &[key.into()])?;
    let value = row.as_ref().map_or(Ok(None), |row| row.json("value"))?;
    Ok(value.cloned())
}

fn store_ai(sql: &Transaction<'_>, config: JsValue) -> Result<()> {
    let query = "INSERT INTO settings(key,value) VALUES('ai',$1) ON CONFLICT(key) DO UPDATE SET \
                 value=excluded.value";
    sql.query(query, &[Param::Json(config)])?;
    Ok(())
}

/// The stored settings over the defaults, with whatever else they hold.
fn chosen(sql: &Transaction<'_>) -> Result<Data> {
    let mut config = Data::new(Some(&AiConfig::default().json()));
    if let Some(stored) = stored(sql, "ai")? {
        config.assign(&stored);
    }
    Ok(config)
}

fn is(value: &JsValue, key: &str, expected: &str) -> bool {
    value.get(key) == Some(&js(expected))
}

/// The settings to begin with `engine`, that still needs a model.
fn beginning(config: &mut Data, engine: &str) {
    let model = match engine {
        "deepseek" => AiConfig::default().extraction_model,
        _ => String::new(),
    };
    config.set("extraction", engine);
    config.set("extraction_model", model);
}

pub struct Setup {
    store: Store,
    engines: Arc<dyn Engines>,
    /// Held while the models are being prepared.
    turn: tokio::sync::Mutex<()>,
    stopping: Cancel,
}

impl Setup {
    pub fn new(store: Store, engines: Arc<dyn Engines>, stopping: Cancel) -> Self {
        Self {
            store,
            engines,
            turn: tokio::sync::Mutex::new(()),
            stopping,
        }
    }

    /// Prepares what is missing until the memory closes. The same failure is told once.
    pub async fn keep(self: Arc<Self>) {
        let mut told = String::new();
        loop {
            if self.on(ModuleId::Memory) {
                let failed = self.tick().await.err();
                let failed = failed.map(|error| error.to_string()).unwrap_or_default();
                if !failed.is_empty() && failed != told {
                    let signals = &self.store.context.signals;
                    signals.log(&format!("[memory] defaults: {failed}"));
                }
                told = failed;
            }
            let waited = self.stopping.or(tokio::time::sleep(PERIOD)).await;
            if waited.is_none() {
                return;
            }
        }
    }

    fn on(&self, module: ModuleId) -> bool {
        self.store.context.switches.enabled(module)
    }

    /// Prepares what is missing. Whoever comes while another one does it waits for it.
    pub async fn tick(&self) -> Result<()> {
        match self.turn.try_lock() {
            Ok(_turn) => self.prepare().await,
            Err(_) => {
                drop(self.turn.lock().await);
                Ok(())
            }
        }
    }

    async fn prepare(&self) -> Result<()> {
        if self.stopping.is_cancelled() {
            return Ok(());
        }
        let engines = self.engines.clone();
        let setup = write(&self.store.context.db, move |sql| {
            begin(sql, engines.as_ref())?;
            stored(sql, SETUP)
        });
        let Some(setup) = setup.await? else {
            return Ok(());
        };
        self.install_missing(&setup).await?;
        if is(&setup, "embedding_state", "pending") || is(&setup, "embedding_state", "downloading")
        {
            self.follow_native().await?;
        }
        let db = &self.store.context.db;
        let now = read(db, |sql| Ok((stored(sql, SETUP)?, chosen(sql)?)));
        let (setup, config) = now.await?;
        let pending = setup.is_some_and(|setup| is(&setup, "provider_state", "pending"));
        if !pending || self.stopping.is_cancelled() {
            return Ok(());
        }
        let (model, detail) = self.first_model(&config).await?;
        if self.stopping.is_cancelled() {
            return Ok(());
        }
        write(db, move |sql| {
            // What the person saved meanwhile stays.
            let current = stored(sql, "ai")?.unwrap_or(JsValue::Null);
            if stringify(&current) != stringify(config.value()) {
                return Ok(());
            }
            let query = "UPDATE settings SET value=json_set(value,'$.extraction_model',$1) WHERE \
                         key='ai'";
            sql.query(query, &[model.as_str().into()])?;
            let state = if model.is_empty() {
                "needs_model"
            } else {
                "ready"
            };
            sql.query(
                "UPDATE settings SET value=json_set(value,'$.provider_state',$1,\
                 '$.provider_detail',$2) WHERE key=$3",
                &[state.into(), detail.into(), SETUP.into()],
            )?;
            Ok(())
        })
        .await
    }

    /// Every local model is kept here, whichever is in use. They come one at a time, and one that
    /// failed or was cancelled waits for the person.
    async fn install_missing(&self, setup: &JsValue) -> Result<()> {
        use LocalModel::{Audio, Decoder, Embeddings, Ocr, Speech, Vision};
        let automatic = self.store.read(MediaSettings::load).await?.automatic;
        let mut models = vec![Embeddings];
        if automatic && self.on(ModuleId::Transcriptions) {
            models.extend([Ocr, Decoder, Vision, Audio, Speech]);
        }
        let state = |model: LocalModel, state| is(&self.engines.model(model), "state", state);
        if models.iter().any(|model| state(*model, "downloading")) {
            return Ok(());
        }
        let waits = is(setup, "embedding_state", "paused") || is(setup, "embedding_state", "error");
        let mut missing = models.into_iter().filter(|model| state(*model, "missing"));
        if let Some(next) = missing.find(|model| *model != Embeddings || !waits) {
            self.engines.install(next)?;
        }
        Ok(())
    }

    /// The native model is used from the moment it is here.
    async fn follow_native(&self) -> Result<()> {
        const WAITED: &str = "value->>'embedding_state' IN ('pending','downloading')";
        let db = &self.store.context.db;
        let native = self.engines.model(LocalModel::Embeddings);
        if is(&native, "state", "ready") {
            let stopping = self.stopping.clone();
            let now = self.store.context.clock.now_ms();
            write(db, move |sql| match stopping.is_cancelled() {
                true => Ok(()),
                false => use_native(sql, now),
            })
            .await?;
            self.store.context.signals.wake_jobs();
        } else if is(&native, "state", "error") {
            let error = string_of(native.get("error"));
            let error = error.unwrap_or_else(|| "No se pudo descargar Gemma".to_owned());
            let query = format!(
                "UPDATE settings SET value=json_set(value,'$.embedding_state','error','$.error',\
                 $1) WHERE key=$2 AND {WAITED}"
            );
            db.query(query, vec![error.into(), SETUP.into()]).await?;
        } else if !is(&native, "state", "downloading") {
            self.engines.install(LocalModel::Embeddings)?;
            let query = format!(
                "UPDATE settings SET value=json_set(value,'$.embedding_state','downloading') \
                 WHERE key=$1 AND {WAITED}"
            );
            db.query(query, vec![SETUP.into()]).await?;
        }
        Ok(())
    }

    /// The model to begin with, and why there is none.
    async fn first_model(&self, config: &Data) -> Result<(String, String)> {
        let engine = config.string("extraction").unwrap_or_default();
        if let Some(program) = Program::named(&engine) {
            let status = self.engines.program(program, &self.stopping).await?;
            let models = match status.get("models") {
                Some(JsValue::Array(models)) => models.as_slice(),
                _ => &[],
            };
            let own = models
                .iter()
                .find(|model| matches!(program, Program::Cli(_)) && truthy(model.get("default")));
            let model = own.or(models.first()).and_then(|model| model.get("id"));
            let detail = string_of(status.get("detail")).unwrap_or_default();
            return Ok((string_of(model).unwrap_or_default(), detail));
        }
        if engine == "ollama" {
            let models = async {
                let url = local_url(&config.string("ollama_url").unwrap_or_default())?;
                let asked = self.engines.ollama(&url, &self.stopping);
                let models = tokio::time::timeout(OLLAMA, asked).await;
                models.map_err(|_| ContractError::internal())?
            };
            let writes = |model: &OllamaModel| {
                let known = format!("{} {}", model.name, model.family);
                let regex = NOT_A_WRITER.as_ref();
                regex.is_none_or(|regex| regex.find(&known).is_none())
            };
            return Ok(match models.await {
                Ok(models) => {
                    let first = models.into_iter().find(writes);
                    (
                        first.map(|model| model.name).unwrap_or_default(),
                        String::new(),
                    )
                }
                Err(_) => {
                    let detail = "Iniciá Ollama y elegí un modelo de generación instalado.";
                    (String::new(), detail.to_owned())
                }
            });
        }
        let model = match engine.as_str() {
            "deepseek" => AiConfig::default().extraction_model,
            _ => String::new(),
        };
        Ok((model, String::new()))
    }

    /// Back to the engine this computer would begin with, without sending anything out.
    async fn recommend(&self) -> Result<JsValue> {
        self.tick().await?;
        let engine = self.engines.preferred();
        write(&self.store.context.db, move |sql| {
            let mut config = chosen(sql)?;
            beginning(&mut config, engine);
            config.set("extraction_reasoning_effort", "");
            config.set("remote_processing_enabled", false);
            let config = config.into_value();
            store_ai(sql, config.clone())?;
            let query = "UPDATE settings SET value=json_set(value,'$.provider_state','pending') \
                         WHERE key=$1";
            sql.query(query, &[SETUP.into()])?;
            Ok(config)
        })
        .await
    }

    async fn mark(&self, state: &str) -> Result<()> {
        let query = "UPDATE settings SET value=json_set(value,'$.embedding_state',$1) WHERE key=$2";
        let db = &self.store.context.db;
        db.query(query, vec![state.into(), SETUP.into()]).await?;
        Ok(())
    }

    async fn save(self: &Arc<Self>, body: Option<&JsValue>, cancel: &Cancel) -> Result<JsValue> {
        let config = CONFIG.parse(body.map(JsValue::to_serde).as_ref());
        let config = config.map_err(ContractError::from)?;
        let text = |key: &str| config[key].as_str().unwrap_or_default();
        let native = text("embedding_model") == NATIVE_EMBEDDING_MODEL;
        // The one in use stays until this one is here.
        let deferred = native
            && config["embeddings_enabled"] == true
            && !is(
                &self.engines.model(LocalModel::Embeddings),
                "state",
                "ready",
            );
        let url = local_url(text("ollama_url"))?;
        let web = ["http:", "https:"].iter().any(|kind| url.starts_with(kind));
        check(web, "URL de Ollama inválida", 422)?;
        if config["remote_processing_enabled"] == true
            && let Some(program) = Program::named(text("extraction"))
        {
            let (model, effort) = (
                text("extraction_model"),
                text("extraction_reasoning_effort"),
            );
            self.engines.test(program, model, effort, cancel).await?;
        }
        if cancel.is_cancelled() {
            return Err(ContractError::internal().into());
        }
        let config = JsValue::from(&config);
        let new = config.clone();
        let saved = write(&self.store.context.db, move |sql| {
            save(sql, &new, deferred, native)
        });
        saved.await?;
        self.store.context.signals.wake_jobs();
        if deferred {
            let own = self.clone();
            tokio::spawn(async move {
                let _ = own.tick().await;
            });
        }
        Ok(config)
    }

    /// An error does not tell the key.
    fn save_key(&self, key: &str, schema: &Schema, body: Option<&JsValue>) -> Result<JsValue> {
        let given = schema.parse(body.map(JsValue::to_serde).as_ref());
        let given = given.map_err(ContractError::from)?;
        let vault = &self.store.context.vault;
        vault.save(key, &Secret::new(JsValue::from(&given)))?;
        Ok(value([("configured", js(true))]))
    }

    async fn check_program(
        &self,
        program: Program,
        schema: &Schema,
        request: &Request,
    ) -> Result<JsValue> {
        let input = schema.parse(request.body.as_ref().map(JsValue::to_serde).as_ref());
        let input = input.map_err(ContractError::from)?;
        let text = |key: &str| input[key].as_str().unwrap_or_default();
        let (model, effort) = (text("model"), text("reasoning_effort"));
        Ok(self
            .engines
            .test(program, model, effort, &request.cancel)
            .await?)
    }

    async fn route(self: &Arc<Self>, route: &'static Route, request: Request) -> Result<Response> {
        let body = request.body.as_ref();
        let cli = || -> Result<Program> {
            let name = request.param("provider").map_or(JsValue::Null, js);
            let named = value([("provider", name)]).to_serde();
            let named = CLI_NAME.parse(Some(&named)).map_err(ContractError::from)?;
            let cli = named["provider"].as_str().and_then(Cli::named);
            Ok(Program::Cli(cli.ok_or_else(ContractError::internal)?))
        };
        let vault = &self.store.context.vault;
        Ok(Response::json(
            200,
            match (route.method, route.path) {
                (_, AI) => self.save(body, &request.cancel).await?,
                ("GET", KIRO) => {
                    let stored = vault.has("kiro")?;
                    let given = std::env::var("KIRO_API_KEY").unwrap_or_default();
                    let configured = stored || SOMETHING.parse(Some(&given.into())).is_ok();
                    let answer = value([("configured", js(configured)), ("stored", js(stored))]);
                    return Ok(Response::json(200, answer).header("Cache-Control", "no-store"));
                }
                ("DELETE", KIRO) => {
                    vault.delete("kiro")?;
                    return Ok(Response {
                        status: 204,
                        headers: Vec::new(),
                        body: Body::Empty,
                    });
                }
                (_, KIRO) => self.save_key("kiro", &KIRO_KEY, body)?,
                (_, DEEPSEEK) => self.save_key("deepseek", &DEEPSEEK_KEY, body)?,
                (_, PROVIDER) => self.recommend().await?,
                (_, NATIVE) => self.engines.model(LocalModel::Embeddings),
                (_, INSTALL) => {
                    self.mark("pending").await?;
                    let status = self.engines.install(LocalModel::Embeddings)?;
                    return Ok(Response::json(202, status));
                }
                (_, CANCEL) => {
                    self.mark("paused").await?;
                    self.engines.cancel(LocalModel::Embeddings).await?
                }
                (_, OPENCODE) => {
                    let program = Program::OpenCode;
                    self.engines.program(program, &request.cancel).await?
                }
                (_, OPENCODE_TEST) => {
                    self.check_program(Program::OpenCode, &OPENCODE_CHECK, &request)
                        .await?
                }
                (_, CLI) => self.engines.program(cli()?, &request.cancel).await?,
                (_, CLI_TEST) => self.check_program(cli()?, &CLI_CHECK, &request).await?,
                _ => return Err(ContractError::internal().into()),
            },
        ))
    }
}

/// The first time, or when the native model is a new one.
fn begin(sql: &Transaction<'_>, engines: &dyn Engines) -> Result<()> {
    let setup = stored(sql, SETUP)?;
    if setup.is_some_and(|setup| is(&setup, "target", NATIVE_EMBEDDING_MODEL)) {
        return Ok(());
    }
    let previous = stored(sql, "ai")?;
    let provider = match &previous {
        Some(_) => "preserved",
        None => {
            let mut config = Data::new(Some(&AiConfig::default().json()));
            beginning(&mut config, engines.preferred());
            let query = "INSERT INTO settings(key,value) VALUES('ai',$1)";
            sql.query(query, &[Param::Json(config.into_value())])?;
            "pending"
        }
    };
    let setup = value([
        ("target", js(NATIVE_EMBEDDING_MODEL)),
        ("embedding_state", js("pending")),
        ("previous_ai", previous.unwrap_or(JsValue::Null)),
        ("provider_state", js(provider)),
    ]);
    let query = "INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET \
                 value=excluded.value";
    sql.query(query, &[SETUP.into(), Param::Json(setup)])?;
    Ok(())
}

/// Everything stored gets its vectors again.
fn use_native(sql: &Transaction<'_>, now: i64) -> Result<()> {
    let mut setup = Data::new(stored(sql, SETUP)?.as_ref());
    if !["pending", "downloading"]
        .contains(&setup.string("embedding_state").unwrap_or_default().as_str())
    {
        return Ok(());
    }
    sql.query(
        "UPDATE settings SET value=json_set(value,'$.embedding_model',$1,'$.embeddings_enabled',\
         json('true')) WHERE key='ai'",
        &[NATIVE_EMBEDDING_MODEL.into()],
    )?;
    let query = "SELECT current_version_id FROM sources WHERE status='active' AND \
                 current_version_id IS NOT NULL";
    for source in &sql.query(query, &[])? {
        let version = text(source, "current_version_id");
        let key = format!("native-migration:{NATIVE_EMBEDDING_MODEL}:{version}");
        let payload = value([("version_id", js(version)), ("index_only", js(true))]);
        enqueue(sql, "process", payload, &key)?;
    }
    let key = format!("entity-index:{NATIVE_EMBEDDING_MODEL}");
    enqueue(sql, "index_entities", value([]), &key)?;
    setup.set("embedding_state", "ready");
    setup.set("completed_at", iso_string(now));
    let query = "UPDATE settings SET value=$1 WHERE key=$2";
    sql.query(query, &[Param::from(&setup), SETUP.into()])?;
    Ok(())
}

fn save(sql: &Transaction<'_>, config: &JsValue, deferred: bool, native: bool) -> Result<()> {
    let previous = stored(sql, "ai")?;
    let before = |key: &str| previous.as_ref().and_then(|previous| previous.get(key));
    let mut kept = Data::new(Some(config));
    if deferred {
        for (key, default) in [
            ("embedding_model", config.get("embedding_model").cloned()),
            ("embeddings_enabled", Some(js(false))),
        ] {
            let known = before(key).filter(|value| **value != JsValue::Null);
            let value = known.cloned().or(default).unwrap_or(JsValue::Null);
            kept.put(key.into(), value);
        }
    }
    let moved = ["embedding_model", "embeddings_enabled"]
        .iter()
        .any(|key| !same(before(key), kept.get(key)));
    if deferred {
        let setup = value([
            ("target", js(NATIVE_EMBEDDING_MODEL)),
            ("embedding_state", js("pending")),
            ("previous_ai", previous.clone().unwrap_or(JsValue::Null)),
            ("provider_state", js("preserved")),
        ]);
        sql.query(
            "INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET \
             value=json_set(value,'$.target',$3,'$.embedding_state','pending')",
            &[
                SETUP.into(),
                Param::Json(setup),
                NATIVE_EMBEDDING_MODEL.into(),
            ],
        )?;
    } else if (previous.is_some() && moved) || !native {
        let query = "UPDATE settings SET value=json_set(value,'$.embedding_state','custom') WHERE \
                     key=$1";
        sql.query(query, &[SETUP.into()])?;
    }
    let query = "UPDATE settings SET value=json_set(value,'$.provider_state','preserved') WHERE \
                 key=$1";
    sql.query(query, &[SETUP.into()])?;
    store_ai(sql, kept.into_value())
}

/// The part of the settings that is asked for from outside.
pub struct Doors(pub Arc<Setup>);

impl Module for Doors {
    fn routes(&self) -> &'static [Route] {
        ROUTES
    }

    fn call(&self, _call: Call) -> Reply<'_, JsValue> {
        Box::pin(async { Err(ContractError::internal()) })
    }

    fn handle(&self, route: &'static Route, request: Request) -> Reply<'_, Response> {
        Box::pin(async move { Ok(self.0.route(route, request).await?) })
    }

    fn close(&self) -> Reply<'_, ()> {
        Box::pin(async {
            drop(self.0.turn.lock().await);
            Ok(())
        })
    }
}
