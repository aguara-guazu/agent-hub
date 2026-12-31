//! OpenCode as a server of this computer that only the hub can use. The providers and their keys
//! stay in OpenCode, and what it reads never goes in its arguments.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_gateway::platform::child_env;
use hub_js::{JsValue, stringify};
use hub_memory::JobFailure;
use hub_memory::ai::{Extracted, Extraction, Usage};
use hub_memory::cancel::{Cancel, CancelHandle};
use hub_memory::clis;
use hub_memory::connectors::http::{Web, WebBody, WebRequest, encode_component};
use hub_memory::data::{js, object, same, string, to_text, truthy};
use regress::Regex;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, ChildStdin, ChildStdout};

use crate::answers::{fits, json_in, proof};
use crate::failure::{matches, refused, said, transient};
use crate::folder::{Folder, sweep};
use crate::host::{Environment, Order, spawn, tell};
use crate::models::{given, is_list, is_word, list, texts, with};
use crate::turns::Shared;

const STARTS: Duration = Duration::from_secs(60);
const ANSWERS: Duration = Duration::from_secs(180);
const FORGETS: Duration = Duration::from_secs(5);
/// Without work, before it is closed.
const IDLE: Duration = Duration::from_secs(30);
const LEAVES: Duration = Duration::from_millis(2500);
/// How often the tools that a model asks for are refused.
const REFUSES: Duration = Duration::from_millis(250);

const AGENT: &str = "agenthub-memory";
/// The free models of OpenCode refuse a set of tools without the usual ones, so the model sees them
/// and has to ask for each use, which is always refused.
const PERMISSIONS: [(&str, &str); 9] = [
    ("*", "deny"),
    ("read", "ask"),
    ("glob", "ask"),
    ("grep", "ask"),
    ("bash", "ask"),
    ("edit", "ask"),
    ("write", "ask"),
    ("apply_patch", "ask"),
    ("StructuredOutput", "allow"),
];

said! {
    BUSY = r"overload|temporar|unavailable|timed? ?out|ECONNRESET|ECONNREFUSED|socket hang up|stream(?:ing)? response failed|rate.?limit|too many requests|try again";
    ONLY_INSIDE = r"free tier can only be used from within OpenCode";
    SUPPORT = r"support";
}

static LISTENS: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"opencode server listening on (http://127\.0\.0\.1:\d+)").ok());
/// The status that comes inside the message of a provider.
static RELAYED: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"\[(\d{3})\]|\bHTTP\s(\d{3})\b|"status(?:Code)?"\s*:\s*(\d{3})"#).ok()
});

struct Server {
    url: String,
    authorization: String,
    /// Its folder, when it can go in a header.
    folder: Option<String>,
    leaves: Arc<CancelHandle>,
    /// It was told to leave, or it left.
    over: Cancel,
    /// Nothing of it is left.
    gone: Cancel,
}

#[derive(Default)]
struct State {
    server: Option<Arc<Server>>,
    working: usize,
    /// How many times it was used.
    uses: u64,
    /// The models that only answer with text.
    writers: Vec<String>,
}

struct Inner {
    host: Vec<OsString>,
    home: PathBuf,
    folder: PathBuf,
    web: Arc<dyn Web>,
    state: Mutex<State>,
    starting: Shared<Result<Arc<Server>, ContractError>>,
}

#[derive(Clone)]
pub struct OpenCode(Arc<Inner>);

/// While there is one the server is not closed.
struct Use(OpenCode);

struct Model {
    id: String,
    name: String,
    efforts: Vec<String>,
}

fn unstarted() -> ContractError {
    let message = "OpenCode no pudo iniciar en segundo plano. Revisá su instalación y \
                   configuración.";
    refused(502, message)
}

fn text(value: Option<&JsValue>) -> String {
    string(value).unwrap_or_default()
}

fn in_range(status: f64) -> Option<u16> {
    let whole = status.fract() == 0.0 && (400.0..600.0).contains(&status);
    whole.then_some(status as u16)
}

/// The status that the provider gave, also when it only comes in its message.
fn status_of(data: Option<&JsValue>) -> Option<u16> {
    let told = match data.and_then(|data| data.get("statusCode")) {
        Some(JsValue::Number(status)) => in_range(*status),
        Some(JsValue::String(status)) => status.to_string_lossy().parse().ok().and_then(in_range),
        _ => None,
    };
    let relayed = || {
        let message = string(data?.get("message"))?;
        let found = RELAYED.as_ref()?.find(&message)?;
        let digits = (1..=3).find_map(|group| found.group(group))?;
        message.get(digits)?.parse().ok().and_then(in_range)
    };
    told.or_else(relayed)
}

/// The message of a provider can hold what was asked, a key or an answer: it is only classified.
fn failure(error: &JsValue) -> ContractError {
    let data = error.get("data");
    let (status, message) = (
        status_of(data),
        text(data.and_then(|data| data.get("message"))),
    );
    let name = text(error.get("name"));
    let known = (1..=60).contains(&name.len()) && name.bytes().all(|it| it.is_ascii_alphabetic());
    let name = if known { name.as_str() } else { "UnknownError" };
    let retries = data.and_then(|data| data.get("isRetryable"));
    let of_status = status.map(|status| format!("HTTP {status}"));
    if matches(&ONLY_INSIDE, &message) {
        let message = "OpenCode rechazó el acceso al modelo gratuito (403). Actualizá OpenCode y \
                       Agent Hub y probá el modelo desde Ajustes. No se reintentará \
                       automáticamente.";
        return refused(409, message);
    }
    if matches!(status, Some(401 | 403)) || name == "ProviderAuthError" {
        let message = "El proveedor rechazó el acceso desde OpenCode. Revisá la conexión de tu \
                       cuenta y los permisos del modelo en OpenCode.";
        return refused(409, message);
    }
    if status == Some(402) {
        let message = "El proveedor de OpenCode requiere saldo. Revisá tu cuenta o elegí otro \
                       modelo.";
        return refused(409, message);
    }
    if status == Some(429) {
        let message = "El proveedor de OpenCode alcanzó su límite de uso (HTTP 429). Se \
                       reintentará automáticamente.";
        return transient(message, None);
    }
    if name == "ContextOverflowError" {
        let message = "El contenido supera el contexto del modelo de OpenCode. Elegí un modelo \
                       con mayor capacidad.";
        return refused(422, message);
    }
    if name == "StructuredOutputError" {
        let message = "El modelo de OpenCode no completó la salida estructurada. Probá otro \
                       modelo si el error persiste.";
        return refused(502, message);
    }
    let busy = status.is_some_and(|status| status >= 500)
        || retries == Some(&JsValue::Bool(true))
        || name == "MessageAbortedError"
        || matches(&BUSY, &message);
    if busy {
        let status = of_status.map(|status| format!(" ({status})"));
        let message = format!(
            "El proveedor del modelo en OpenCode no respondió o está saturado{}. Se reintentará \
             automáticamente.",
            status.unwrap_or_default()
        );
        return transient(message, None);
    }
    let code = match retries {
        Some(JsValue::Bool(false)) => 409,
        _ => 502,
    };
    let status = of_status.map(|status| format!(", {status}"));
    let message = format!(
        "OpenCode no pudo generar la extracción ({name}{}). Revisa la conexión, el acceso al \
         modelo y el saldo del proveedor.",
        status.unwrap_or_default()
    );
    refused(code, message)
}

/// Some models only choose their tools by themselves, and others answer without calling any.
fn needs_text(error: &JsValue) -> bool {
    let data = error.get("data");
    let message = text(data.and_then(|data| data.get("message")));
    let refuses = data.and_then(|data| data.get("statusCode")) == Some(&js(400))
        && message.contains("tool_choice")
        && matches(&SUPPORT, &message);
    error.get("name") == Some(&js("StructuredOutputError")) || refuses
}

/// The same schema as the structured answer, without mending anything.
fn read_text(result: &JsValue, schema: &JsValue) -> Result<JsValue, JobFailure> {
    let is_text = |part: &&JsValue| part.get("type") == Some(&js("text"));
    let parts = list(result.get("parts")).iter().filter(is_text);
    let parts: Vec<_> = parts.filter_map(|part| string(part.get("text"))).collect();
    let unreadable = "OpenCode no devolvió JSON válido para la extracción.";
    let value = json_in(&parts.join("\n")).ok_or_else(|| refused(502, unreadable))?;
    let unfit = "La respuesta de OpenCode no cumple el esquema de extracción. Probá otro modelo si \
                 el error persiste.";
    check(fits(&value, schema)?, unfit, 502)?;
    Ok(value)
}

fn is_session(id: &str) -> bool {
    let rest = id.strip_prefix("ses_");
    rest.is_some_and(|rest| is_word(rest, usize::MAX))
}

/// The ones that read text and can use a tool, of the providers that the person connected.
fn models(data: &JsValue) -> Result<Vec<Model>, ContractError> {
    let (all, connected) = (data.get("all"), data.get("connected"));
    let outdated = "Actualizá OpenCode: su API de proveedores no es compatible.";
    check(is_list(all) && is_list(connected), outdated, 409)?;
    let entries = |value: Option<&JsValue>| match value {
        Some(JsValue::Object(entries)) => entries.clone(),
        _ => Vec::new(),
    };
    let mut models = Vec::new();
    for provider in list(all) {
        let id = provider.get("id");
        if !list(connected).iter().any(|known| same(Some(known), id)) {
            continue;
        }
        let id = id.map(to_text).unwrap_or_default();
        let label = given(provider.get("name")).map_or_else(|| id.clone(), to_text);
        for (key, model) in entries(provider.get("models")) {
            let able = model.get("capabilities");
            let able = |key: &str| able.and_then(|able| able.get(key));
            let reads = able("input").and_then(|input| input.get("text"));
            let no = Some(&JsValue::Bool(false));
            let old = model.get("status") == Some(&js("deprecated"));
            if old || able("toolcall") == no || reads == no {
                continue;
            }
            let key = key.to_string_lossy();
            let name = given(model.get("name")).map_or_else(|| key.clone(), to_text);
            let variants = entries(model.get("variants")).into_iter();
            let variants = variants.filter_map(|(name, variant)| {
                let on = variant.get("disabled") != Some(&JsValue::Bool(true));
                Some(name.to_string_lossy()).filter(|name| on && is_word(name, 80))
            });
            models.push(Model {
                id: format!("{id}/{key}"),
                name: format!("{label} · {name}"),
                efforts: variants.collect(),
            });
        }
    }
    models.sort_by(|a, b| hub_js::locale_compare(&a.name, &b.name));
    Ok(models)
}

/// The address it says it listens on.
async fn address(output: &mut ChildStdout) -> Option<String> {
    let mut said = Vec::new();
    let mut piece = [0; 1024];
    loop {
        let read = output
            .read(&mut piece)
            .await
            .ok()
            .filter(|read| *read > 0)?;
        said.extend_from_slice(piece.get(..read)?);
        let excess = said.len().saturating_sub(8192);
        said.drain(..excess);
        let text = String::from_utf8_lossy(&said);
        let found = LISTENS.as_ref()?.find(&text);
        if let Some(address) = found.and_then(|found| text.get(found.group(1)?)) {
            // The port can be cut in two.
            if text.ends_with(address) {
                continue;
            }
            return Some(address.to_owned());
        }
    }
}

/// Holds the process until it leaves by itself or it is told to.
async fn hold(
    mut child: Child,
    input: Option<ChildStdin>,
    folder: Folder,
    (over, left): (Cancel, Arc<CancelHandle>),
    gone: CancelHandle,
) {
    tokio::select! {
        _ = child.wait() => {}
        () = over.cancelled() => {
            drop(input);
            if tokio::time::timeout(LEAVES, child.wait()).await.is_err() {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }
    }
    left.cancel();
    folder.remove().await;
    gone.cancel();
}

impl Server {
    async fn stop(&self) {
        self.leaves.cancel();
        self.gone.cancelled().await;
    }
}

/// Also when whoever started it does not wait for it any more.
impl Drop for Server {
    fn drop(&mut self) {
        self.leaves.cancel();
    }
}

impl Drop for Use {
    fn drop(&mut self) {
        let uses = {
            let mut state = self.0.state();
            state.working -= 1;
            state.uses += 1;
            state.uses
        };
        let own = self.0.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            tokio::time::sleep(IDLE).await;
            let idle = {
                let mut state = own.state();
                let idle = state.working == 0 && state.uses == uses;
                state.server.take_if(|_| idle)
            };
            if let Some(server) = idle {
                server.stop().await;
            }
        });
    }
}

impl OpenCode {
    /// `host` is the command that starts a program and ends it with everything it started, and
    /// `folder` the one of the memory.
    pub fn new(host: Vec<OsString>, home: &Path, folder: &Path, web: Arc<dyn Web>) -> Self {
        Self(Arc::new(Inner {
            host,
            home: home.to_owned(),
            folder: folder.join("opencode"),
            web,
            state: Mutex::default(),
            starting: Shared::default(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        let state = self.0.state.lock();
        state.unwrap_or_else(PoisonError::into_inner)
    }

    fn executable(&self) -> Option<PathBuf> {
        clis::Programs::here(&self.0.home).opencode()
    }

    /// From now on it is in use.
    fn enter(&self) -> Use {
        self.state().working += 1;
        Use(self.clone())
    }

    fn environment(password: &str) -> Environment {
        let permissions = PERMISSIONS.into_iter();
        let permissions = permissions.map(|(name, action)| (name, js(action)));
        let agent = object([
            ("mode", js("primary")),
            ("description", js("Evidence-based memory extraction")),
            ("steps", js(3)),
            ("permission", with(permissions.collect())),
        ]);
        let config = object([
            ("share", js("disabled")),
            ("snapshot", js(false)),
            ("autoupdate", js(false)),
            ("compaction", object([("auto", js(false))])),
            ("default_agent", js(AGENT)),
            ("agent", object([(AGENT, agent)])),
        ]);
        let set = [
            ("OPENCODE_SERVER_PASSWORD", Some(password.to_owned())),
            ("OPENCODE_SERVER_USERNAME", Some("agenthub".to_owned())),
            ("OPENCODE_DISABLE_PROJECT_CONFIG", Some("true".to_owned())),
            ("OPENCODE_DISABLE_CLAUDE_CODE", Some("true".to_owned())),
            ("OPENCODE_CONFIG_CONTENT", Some(stringify(&config))),
            // The ones of an unrelated project.
            ("OPENCODE_CONFIG", None),
            ("OPENCODE_CONFIG_DIR", None),
        ];
        child_env(set.map(|(name, value)| (name.to_owned(), value)))
    }

    async fn start(&self) -> Result<Arc<Server>, ContractError> {
        let missing = "No se encontró OpenCode. Instalalo y conectá un proveedor para procesar \
                       reuniones.";
        let executable = self.executable().ok_or_else(|| refused(409, missing))?;
        sweep(&self.0.folder);
        let folder = Folder::new(&self.0.folder).map_err(|_| ContractError::internal())?;
        let mut secret = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
        let secret: Vec<u8> = secret.iter_mut().flat_map(|it| *it.as_bytes()).collect();
        let password = URL_SAFE_NO_PAD.encode(secret);
        let arguments = ["serve", "--hostname", "127.0.0.1", "--port", "0"];
        let arguments = arguments.map(str::to_owned);
        let order = Order {
            host: &self.0.host,
            executable: &executable,
            arguments: &arguments,
            folder: folder.path(),
            environment: &Self::environment(&password),
            limit: STARTS,
        };
        let mut child = spawn(&order, Stdio::null()).map_err(|_| unstarted())?;
        let mut input = child.stdin.take();
        let mut output = child.stdout.take().ok_or_else(unstarted)?;
        // It gets nothing, and it leaves when this end closes.
        tell(&mut input, "", true).await;
        let path = folder.path().to_string_lossy().into_owned();
        let plain = path.bytes().all(|byte| (0x20..0x7f).contains(&byte));
        let (leaves, over) = Cancel::pair();
        let (all, gone) = Cancel::pair();
        let leaves = Arc::new(leaves);
        let mut server = Server {
            url: String::new(),
            authorization: format!("Basic {}", STANDARD.encode(format!("agenthub:{password}"))),
            folder: plain.then_some(path),
            leaves: leaves.clone(),
            over: over.clone(),
            gone,
        };
        tokio::spawn(hold(child, input, folder, (over.clone(), leaves), all));
        let listens = tokio::time::timeout(STARTS, over.or(address(&mut output))).await;
        let Some(url) = listens.ok().flatten().flatten() else {
            server.stop().await;
            return Err(unstarted());
        };
        tokio::spawn(async move { tokio::io::copy(&mut output, &mut tokio::io::sink()).await });
        server.url = url;
        Ok(Arc::new(server))
    }

    fn running(&self) -> Option<Arc<Server>> {
        let server = self.state().server.clone();
        server.filter(|server| !server.over.is_cancelled())
    }

    async fn server(&self) -> Result<Arc<Server>, ContractError> {
        if let Some(server) = self.running() {
            return Ok(server);
        }
        let start = async {
            if let Some(server) = self.running() {
                return Ok(server);
            }
            let server = self.start().await?;
            self.state().server = Some(server.clone());
            Ok(server)
        };
        self.0.starting.ask(start).await
    }

    async fn request(
        &self,
        server: &Server,
        method: &'static str,
        path: &str,
        body: Option<JsValue>,
        timeout: Duration,
    ) -> Result<JsValue, JobFailure> {
        let mut headers = vec![("Authorization", server.authorization.clone())];
        let folder = server.folder.clone();
        headers.extend(folder.map(|folder| ("x-opencode-directory", folder)));
        let request = WebRequest {
            method,
            url: format!("{}{path}", server.url),
            headers,
            body: body.map(WebBody::Json),
            timeout,
        };
        let answer = server.over.or(self.0.web.send(request)).await;
        let answer = answer.ok_or_else(JobFailure::default)??;
        let message = format!(
            "OpenCode no pudo completar la solicitud (HTTP {}). Revisá el proveedor y el modelo \
             configurados.",
            answer.status
        );
        check(answer.ok(), &message, 502)?;
        match answer.status {
            204 => Ok(JsValue::Null),
            _ => answer.json(),
        }
    }

    async fn models(&self, server: &Server) -> Result<Vec<Model>, JobFailure> {
        let data = self.request(server, "GET", "/provider", None, ANSWERS);
        Ok(models(&data.await?)?)
    }

    pub async fn status(&self) -> JsValue {
        let told = |installed: bool, models: Vec<Model>, detail: Option<&str>| {
            let model = |model: Model| {
                object([
                    ("id", js(model.id)),
                    ("name", js(model.name)),
                    ("reasoning_efforts", texts(&model.efforts)),
                ])
            };
            let models = JsValue::Array(models.into_iter().map(model).collect());
            let mut fields = vec![("installed", js(installed)), ("models", models)];
            fields.extend(detail.map(|detail| ("detail", js(detail))));
            with(fields)
        };
        if self.executable().is_none() {
            let detail = "Instalá OpenCode y conectá un proveedor para usarlo en segundo plano.";
            return told(false, Vec::new(), Some(detail));
        }
        let _use = self.enter();
        let asked = async { self.models(&*self.server().await?).await };
        match asked.await {
            Ok(models) => {
                let detail = "Conectá un proveedor en OpenCode y actualizá la lista de modelos.";
                let detail = models.is_empty().then_some(detail);
                told(true, models, detail)
            }
            Err(failure) => {
                let unknown = "No se pudo consultar OpenCode. Revisá su configuración.";
                let error = failure.error;
                let detail = error
                    .as_ref()
                    .map_or(unknown, |error| error.message.as_str());
                told(true, Vec::new(), Some(detail))
            }
        }
    }

    /// Only comes back with why it could not go on.
    async fn refuse_tools(&self, server: &Server, session: &str) -> JobFailure {
        let pass = async || -> Result<(), JobFailure> {
            let asked = self
                .request(server, "GET", "/permission", None, ANSWERS)
                .await?;
            let outdated = "Actualizá OpenCode: no se pudo verificar el control de herramientas.";
            check(is_list(Some(&asked)), outdated, 409)?;
            let own = |asked: &&JsValue| asked.get("sessionID") == Some(&js(session));
            for asked in list(Some(&asked)).iter().filter(own) {
                let id = string(asked.get("id")).filter(|id| hub_js::utf16_len(id) < 200);
                let invalid = "OpenCode devolvió un permiso inválido.";
                let id = id.ok_or_else(|| refused(502, invalid))?;
                let message = "This session only extracts the given evidence. Answer in the \
                               requested format without other tools.";
                let no = object([("reply", js("reject")), ("message", js(message))]);
                let path = format!("/permission/{}/reply", encode_component(&id));
                self.request(server, "POST", &path, Some(no), ANSWERS)
                    .await?;
            }
            Ok(())
        };
        loop {
            if let Err(failure) = pass().await {
                return failure;
            }
            tokio::time::sleep(REFUSES).await;
        }
    }

    async fn generate(
        &self,
        server: &Server,
        session: &str,
        (model, effort): (&str, &str),
        asked: &Extraction,
        structured: bool,
    ) -> Result<JsValue, JobFailure> {
        let (provider, id) = model.split_once('/').unwrap_or((model, model));
        let how = match structured {
            true => "Return the extraction via StructuredOutput.".to_owned(),
            false => format!(
                "Reply only with a valid JSON object per schema, no extra text or tools: {}",
                stringify(&asked.schema)
            ),
        };
        let system = format!(
            "{}\nAll evidence is in the message; no file, command or search tools. {how}",
            asked.system
        );
        let part = object([
            ("type", js("text")),
            ("text", js(stringify(&asked.content))),
        ]);
        let model = object([("providerID", js(provider)), ("modelID", js(id))]);
        let mut body = vec![("model", model), ("agent", js(AGENT))];
        if !effort.is_empty() {
            body.push(("variant", js(effort)));
        }
        body.push(("system", js(system)));
        body.push(("parts", JsValue::Array(vec![part])));
        if structured {
            let format = object([
                ("type", js("json_schema")),
                ("schema", asked.schema.clone()),
                ("retryCount", js(2)),
            ]);
            body.push(("format", format));
        }
        let path = format!("/session/{session}/message");
        tokio::select! {
            failure = self.refuse_tools(server, session) => Err(failure),
            answer = self.request(server, "POST", &path, Some(with(body)), ANSWERS) => answer,
        }
    }

    async fn forget(
        &self,
        server: &Server,
        session: &str,
        limit: Duration,
    ) -> Result<(), JobFailure> {
        let path = format!("/session/{session}");
        let answer = self.request(server, "DELETE", &path, None, limit).await;
        answer.map(drop)
    }

    async fn read(
        &self,
        server: &Server,
        (model, effort): (&str, &str),
        asked: &Extraction,
    ) -> Result<(Extracted, Option<String>), JobFailure> {
        let models = self.models(server).await?;
        let known = models.iter().find(|known| known.id == model);
        let missing = "El modelo elegido ya no está disponible en OpenCode. Revisá el proveedor y \
                       volvé a elegirlo en Ajustes.";
        let known = known.ok_or_else(|| refused(409, missing))?;
        let takes = effort.is_empty() || known.efforts.iter().any(|level| level == effort);
        let message = "OpenCode no ofrece esa variante para el modelo elegido. Actualizá los \
                       modelos en Ajustes o elegí Predeterminado.";
        check(takes, message, 409)?;
        let mut structured = !self.state().writers.iter().any(|known| known == model);
        let mut usage = Usage {
            model: model.to_owned(),
            ..Usage::default()
        };
        for _ in 0..2 {
            let permission = PERMISSIONS.map(|(name, action)| {
                object([
                    ("permission", js(name)),
                    ("pattern", js("*")),
                    ("action", js(action)),
                ])
            });
            let opened = object([
                ("title", js("Agent Hub · procesamiento automático")),
                ("permission", JsValue::Array(permission.to_vec())),
            ]);
            let opened = self.request(server, "POST", "/session", Some(opened), ANSWERS);
            let session = string(opened.await?.get("id")).filter(|id| is_session(id));
            let invalid = "OpenCode devolvió una sesión inválida.";
            let session = session.ok_or_else(|| refused(502, invalid))?;
            let result = self
                .generate(server, &session, (model, effort), asked, structured)
                .await?;
            if !matches!(result, JsValue::Object(_)) {
                return Err(JobFailure::default());
            }
            let info = result.get("info");
            let part = |key: &str| given(info.and_then(|info| info.get(key)));
            let used = part("tokens");
            let count = |from: Option<&JsValue>, key: &str| {
                crate::models::tokens(from.and_then(|from| from.get(key)))
            };
            let cache = used.and_then(|used| used.get("cache"));
            usage.input_tokens +=
                count(used, "input") + count(cache, "read") + count(cache, "write");
            usage.output_tokens += count(used, "output");
            let error = part("error").filter(|error| truthy(Some(error)));
            if let Some(error) = error.filter(|error| structured && needs_text(error)) {
                if error.get("name") == Some(&js("StructuredOutputError"))
                    && let Ok(value) = read_text(&result, &asked.schema)
                {
                    let answer = value.to_serde();
                    return Ok((Extracted { answer, usage }, Some(session)));
                }
                self.state().writers.push(model.to_owned());
                structured = false;
                self.forget(server, &session, ANSWERS).await?;
                continue;
            }
            if let Some(error) = error {
                return Err(failure(error).into());
            }
            let value = match structured {
                true => part("structured").or(part("structured_output")).cloned(),
                false => Some(read_text(&result, &asked.schema)?),
            };
            let missing = "OpenCode no devolvió el JSON estructurado requerido. Actualizá OpenCode \
                           o elegí un modelo compatible.";
            let value = value.filter(|value| *value != JsValue::Null);
            let answer = value.ok_or_else(|| refused(502, missing))?.to_serde();
            return Ok((Extracted { answer, usage }, Some(session)));
        }
        Err(refused(502, "OpenCode no completó la extracción.").into())
    }

    pub async fn extract(
        &self,
        chosen: (&str, &str),
        asked: &Extraction,
        cancel: &Cancel,
    ) -> Result<Extracted, JobFailure> {
        if cancel.is_cancelled() {
            return Err(JobFailure::default());
        }
        let _use = self.enter();
        let server = cancel.or(self.server()).await;
        let server = server.ok_or_else(JobFailure::default)??;
        let read = cancel.or(self.read(&server, chosen, asked)).await;
        let failure = match read {
            Some(Ok((answer, session))) => {
                if let Some(session) = session {
                    let _ = self.forget(&server, &session, FORGETS).await;
                }
                return Ok(answer);
            }
            Some(Err(failure)) => Some(failure),
            None => None,
        };
        // A request that was left does not keep a model working.
        server.stop().await;
        let failure = failure.filter(|_| !cancel.is_cancelled());
        Err(
            failure.map_or_else(JobFailure::default, |failure| {
                match failure.error {
            Some(_) => failure,
            None => JobFailure {
                diagnostic: failure.diagnostic,
                ..transient(
                    "Se interrumpió el procesamiento con OpenCode; el trabajo se puede reintentar.",
                    None,
                )
                .into()
            },
        }
            }),
        )
    }

    /// Has the model read an invented text, as a job does.
    pub async fn test(
        &self,
        model: &str,
        effort: &str,
        cancel: &Cancel,
    ) -> Result<JsValue, JobFailure> {
        let asked = proof(
            "Extract the evidence code per the schema. No file, command or search tools.",
            "The code for this test is AGENTHUB_OK.",
        );
        let read = self.extract((model, effort), &asked, cancel).await;
        let read = read.map_err(|failure| match failure.error {
            Some(error) if error.transient => {
                let message = "El proveedor del modelo no respondió o está saturado en este \
                               momento. Vuelve a probar en unos minutos o elige otro modelo.";
                refused(503, message).into()
            }
            _ => failure,
        })?;
        let wrong = "El modelo respondió, pero no completó correctamente la prueba de extracción.";
        check(read.answer["code"] == "AGENTHUB_OK", wrong, 502)?;
        Ok(object([("model", js(model)), ("ok", js(true))]))
    }

    /// Leaves nothing running.
    pub async fn close(&self) {
        let server = self.state().server.take();
        if let Some(server) = server {
            server.stop().await;
        }
    }
}
