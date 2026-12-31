//! The models with which Kiro CLI works in a team: the ones of its third engine, which its list for
//! reading sources does not have.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::JobFailure;
use hub_memory::data::{js, object, string, to_text, truthy};
use tokio::time::Instant;

use crate::failure::{matches, said, transient};
use crate::host::{Ended, Input, Listener, Next};
use crate::models::{Model, Status, call, known, of_kiro, of_kiro_session};
use crate::programs::{Programs, acp_greeting, owned};
use crate::turns::Shared;

const ANSWERS: Duration = Duration::from_secs(8);
const FRESH: Duration = Duration::from_secs(60);
/// Before asking again a program that did not answer.
const RESTS: Duration = Duration::from_secs(15);

const NEEDS_LOGIN: &str = "kiro_auth_required";
const UNSUPPORTED: &str = "kiro_v3_unsupported";
const UNAVAILABLE: &str = "kiro_catalog_unavailable";

const OF_SESSION: &str = "La lista proviene de la sesión ACP del motor v3 de Kiro CLI.";

said! {
    LOGIN = r"not (?:logged|signed) in|(?:log|sign)[ -]?in required|authentication (?:failed|required)|(?:expired|invalid) (?:session|token)|(?:token|session) (?:has )?expired|no (?:valid )?credentials|\bunauthorized\b";
    OLD = r#"(?:unexpected|unknown|unrecognized|unsupported) (?:argument|option|subcommand)[^\n]*(?:--agent-engine|\bacp\b)|invalid value[^\n]*['"]v3['"][^\n]*--agent-engine"#;
}

/// The codes are the ones of JSON-RPC.
fn refusal(code: Option<f64>, message: &str) -> ContractError {
    let is = |known: f64| code == Some(known);
    if is(-32000.0) || matches(&LOGIN, message) {
        let message = "Iniciá sesión en Kiro CLI para consultar los modelos de la cuenta.";
        return ContractError::coded(409, message, NEEDS_LOGIN);
    }
    if is(-32601.0) || matches(&OLD, message) {
        let message = "La versión instalada de Kiro CLI no admite el protocolo del motor v3. \
                       Actualizá la CLI.";
        return ContractError::coded(409, message, UNSUPPORTED);
    }
    let message = "Kiro CLI no pudo consultar los modelos del motor v3 en este momento. Volvé a \
                   intentar.";
    transient(message, Some(UNAVAILABLE))
}

fn unavailable() -> ContractError {
    refusal(None, "")
}

fn is(error: &ContractError, codes: &[&str]) -> bool {
    let code = error.code.as_deref();
    code.is_some_and(|code| codes.contains(&code))
}

fn told(ended: Ended) -> ContractError {
    match ended {
        Ended::Refused(error) if is(&error, &[NEEDS_LOGIN, UNSUPPORTED, UNAVAILABLE]) => error,
        Ended::Failed(output) => refusal(None, &output),
        _ => unavailable(),
    }
}

/// Opens a session only to read what it offers.
struct Session<'a> {
    folder: &'a Path,
    id: Option<String>,
    /// What came of a session before the answer that names it.
    early: HashMap<String, Vec<Model>>,
    models: Vec<Model>,
}

fn code(error: Option<&JsValue>) -> Option<f64> {
    match error?.get("code")? {
        JsValue::Number(code) => Some(*code),
        // Any other code is an unknown one.
        _ => Some(0.0),
    }
}

fn message(error: Option<&JsValue>) -> String {
    let message = error.and_then(|error| error.get("message"));
    let message = message.filter(|message| **message != JsValue::Null);
    message.map(to_text).unwrap_or_default()
}

impl Session<'_> {
    fn update(&mut self, packet: &JsValue) {
        if packet.get("method") != Some(&js("session/update")) {
            return;
        }
        let params = packet.get("params");
        let update = params.and_then(|params| params.get("update"));
        let part = |key: &str| update.and_then(|update| update.get(key));
        let options = part("configOptions");
        let of = params.and_then(|params| string(params.get("sessionId")));
        let own = part("sessionUpdate") == Some(&js("config_option_update"))
            && crate::models::is_list(options);
        let Some(of) = of.filter(|_| own) else {
            return;
        };
        let models = of_kiro_session(options);
        match &self.id {
            Some(id) if *id == of => self.models = models,
            None if !models.is_empty() => {
                self.early.insert(of, models);
            }
            _ => {}
        }
    }
}

impl Listener for Session<'_> {
    fn hear(&mut self, packet: &JsValue) -> Result<Next, ContractError> {
        let answers = |id: i32| packet.get("id") == Some(&js(id)) && !truthy(packet.get("method"));
        let (error, result) = (packet.get("error"), packet.get("result"));
        let failed = truthy(error);
        if answers(0) {
            let version = result.and_then(|result| result.get("protocolVersion"));
            if failed || version != Some(&js(1)) {
                let code = code(error).filter(|code| *code != -32602.0);
                return Err(refusal(code.or(Some(-32601.0)), &message(error)));
            }
            let params = object([
                ("cwd", js(self.folder.to_string_lossy().as_ref())),
                ("mcpServers", JsValue::Array(Vec::new())),
            ]);
            return Ok(Next::Say(vec![call(1, "session/new", params)]));
        }
        if answers(1) {
            if failed {
                return Err(refusal(code(error), &message(error)));
            }
            let id = result.and_then(|result| string(result.get("sessionId")));
            let id = id.filter(|id| !id.is_empty()).ok_or_else(unavailable)?;
            let options = result.and_then(|result| result.get("configOptions"));
            let early = self.early.remove(&id);
            self.models = early.unwrap_or_else(|| of_kiro_session(options));
            self.id = Some(id);
        } else {
            self.update(packet);
        }
        Ok(match self.models.is_empty() {
            true => Next::Listen,
            false => Next::Over,
        })
    }
}

#[derive(Default)]
struct Known {
    executable: Option<PathBuf>,
    status: Option<(Instant, Status)>,
    rests: Option<Instant>,
}

#[derive(Default)]
pub struct KiroFleet {
    known: Mutex<Known>,
    shared: Shared<(PathBuf, Status)>,
}

impl KiroFleet {
    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn status(&self, programs: &Programs, executable: Option<PathBuf>) -> Status {
        {
            let mut known = self.known();
            if known.executable != executable {
                *known = Known {
                    executable: executable.clone(),
                    ..Known::default()
                };
            }
        }
        let Some(executable) = executable else {
            let detail = "Instalá Kiro CLI e iniciá sesión desde su terminal.";
            return Status::new(false, Vec::new(), detail);
        };
        loop {
            {
                let known = self.known();
                let rests = known.rests.is_some_and(|until| Instant::now() < until);
                let fresh = |(at, _): &&(Instant, Status)| rests || at.elapsed() < FRESH;
                if let Some((_, status)) = known.status.as_ref().filter(fresh) {
                    return status.clone();
                }
            }
            let asked = async {
                let status = self.renew(programs, &executable).await;
                (executable.clone(), status)
            };
            let (of, status) = self.shared.ask(asked).await;
            if of == executable {
                return status;
            }
        }
    }

    async fn renew(&self, programs: &Programs, executable: &Path) -> Status {
        let previous = self.known().status.clone();
        let found = discover(programs, executable).await;
        let mut known = self.known();
        let current = known.executable.as_deref() == Some(executable);
        let (kept, status) = match (found, previous) {
            (Ok(status), _) => (Some((Instant::now(), status.clone())), status),
            (Err(error), Some((at, previous))) if error.transient => {
                let detail = format!(
                    "Kiro CLI no pudo actualizar el catálogo. Se muestran los últimos modelos que \
                     informó (consulta: {}).",
                    previous.checked_at
                );
                let stale = Status {
                    detail: Some(detail),
                    ..previous
                };
                if current {
                    known.rests = Some(Instant::now() + RESTS);
                }
                (Some((at, stale.clone())), stale)
            }
            (Err(error), _) => (None, Status::new(true, Vec::new(), error.message)),
        };
        if current {
            known.status = kept;
        }
        status
    }
}

async fn of_session(programs: &Programs, executable: &Path) -> Result<Status, ContractError> {
    let folder = programs.run_folder().map_err(|_| unavailable())?;
    let arguments = owned(["acp", "--agent-engine=v3"]);
    let mut session = Session {
        folder: folder.path(),
        id: None,
        early: HashMap::new(),
        models: Vec::new(),
    };
    let input = (Input::Talk(acp_greeting(), &mut session), ANSWERS);
    let ran = programs
        .run_fleet(executable, folder.path(), &arguments, input)
        .await;
    let models = session.models;
    folder.remove().await;
    ran.map_err(told)?;
    match models.is_empty() {
        true => Err(unavailable()),
        false => Ok(Status::new(true, models, OF_SESSION)),
    }
}

async fn of_list(programs: &Programs, executable: &Path) -> Result<Vec<Model>, JobFailure> {
    let folder = programs.run_folder().map_err(|_| unavailable())?;
    let arguments = owned([
        "chat",
        "--agent-engine",
        "v3",
        "--list-models",
        "--format",
        "json",
    ]);
    let input = (Input::Whole(""), ANSWERS);
    let ran = programs
        .run_fleet(executable, folder.path(), &arguments, input)
        .await;
    folder.remove().await;
    Ok(known(of_kiro(&ran.map_err(told)?)?))
}

async fn discover(programs: &Programs, executable: &Path) -> Result<Status, ContractError> {
    match of_session(programs, executable).await {
        Err(error) if !is(&error, &[NEEDS_LOGIN, UNSUPPORTED]) => {}
        told => return told,
    }
    match of_list(programs, executable).await {
        Ok(models) if !models.is_empty() => {
            let detail = "La lista proviene de la consulta de modelos del motor v3 de Kiro CLI.";
            return Ok(Status::new(true, models, detail));
        }
        Err(JobFailure {
            error: Some(error), ..
        }) if is(&error, &[NEEDS_LOGIN]) => return Err(*error),
        _ => {}
    }
    of_session(programs, executable).await
}
