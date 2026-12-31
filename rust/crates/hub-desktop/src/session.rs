//! `session.ts`: the wait for the core to answer and give the desktop its session, and the calls
//! that the desktop makes with it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hmac::{Hmac, Mac};
use hub_contracts::Secret;
use hub_contracts::core::UpgradeStatus;
use hub_js::JsValue;
pub use reqwest::Method;
use serde_json::Value;
use sha2::Sha256;
use tokio::time::{Instant, timeout_at};

use crate::stored_pdf::{File, Files};
use crate::{BoxFuture, Error, http, lock};

/// Bound of the whole handshake while the core shows no progress.
pub const SESSION_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_LIMIT: Duration = Duration::from_secs(3);
const UPGRADE_EVERY: Duration = Duration::from_millis(750);
const AGAIN_AFTER: Duration = Duration::from_millis(100);
const CALL_LIMIT: Duration = Duration::from_secs(5);
const SERVICE: &str = "agenthub-control-plane";

/// Who shows the progress of a migration of the data.
pub trait Upgrading: Send {
    /// A failure is kept as the last one of the wait.
    fn show(&mut self, status: UpgradeStatus) -> BoxFuture<'_, Result<(), String>>;
}

/// Shows nothing.
pub struct Unshown;

impl Upgrading for Unshown {
    fn show(&mut self, _: UpgradeStatus) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

enum Step {
    Session(Secret),
    Upgrading,
}

struct Wait<'a> {
    client: reqwest::Client,
    base_url: &'a str,
    bootstrap: &'a Secret,
    limit: Duration,
    deadline: Instant,
    /// Pid and revision of the last state of the migration.
    revision: String,
    last_error: String,
}

/// Gives the access token of the session. While the core migrates, the time limit starts over with
/// every change of its state.
pub async fn wait_for_desktop_session(
    base_url: &str,
    bootstrap: &Secret,
    failed: impl Fn() -> bool + Send,
    limit: Duration,
    upgrading: &mut dyn Upgrading,
) -> Result<Secret, Error> {
    let mut wait = Wait {
        client: http::client().map_err(Error::Startup)?,
        base_url,
        bootstrap,
        limit,
        deadline: Instant::now() + limit,
        revision: String::new(),
        last_error: "core no disponible".to_owned(),
    };
    while Instant::now() < wait.deadline {
        if failed() {
            return Err(Error::Startup(format!(
                "el core se cerró al arrancar y no se pudo reiniciar ({})",
                wait.last_error
            )));
        }
        match wait.step(upgrading).await {
            Ok(Step::Session(token)) => return Ok(token),
            Ok(Step::Upgrading) => {
                tokio::time::sleep(UPGRADE_EVERY).await;
                continue;
            }
            Err(error) => wait.last_error = error,
        }
        let left = wait.deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(left.min(AGAIN_AFTER)).await;
    }
    Err(Error::Startup(format!(
        "Se agotó el tiempo de arranque: {}",
        wait.last_error
    )))
}

impl Wait<'_> {
    async fn step(&mut self, upgrading: &mut dyn Upgrading) -> Result<Step, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        // Both requests of one turn share the time of one.
        let until = Instant::now() + left.clamp(Duration::from_millis(1), REQUEST_LIMIT);
        let base = self.base_url;
        let health = self.client.get(format!("{base}/health"));
        let (status, body) = answer(health, until).await?;
        if !status.is_success() {
            return Err(format!("salud del core: HTTP {}", status.as_u16()));
        }
        let identity = hub_js::parse(&body).map_err(|error| error.to_string())?;
        if text(identity.get("service")) != Some(SERVICE.to_owned()) {
            return Err(format!("Otro servicio responde en {base}"));
        }
        if let Some(state) = identity.get("upgrade").filter(|state| truthy(state)) {
            self.upgrade(state, &identity, upgrading).await?;
            return Ok(Step::Upgrading);
        }
        let session = self.client.post(format!("{base}/api/auth/desktop-session"));
        let session = session.bearer_auth(self.bootstrap.expose());
        let (status, body) = answer(session, until).await?;
        if !status.is_success() {
            return Err(format!(
                "sesión local: HTTP {}. Otro proceso puede estar usando {base}",
                status.as_u16()
            ));
        }
        let payload = hub_js::parse(&body).map_err(|error| error.to_string())?;
        match text(payload.get("access_token")) {
            Some(token) if !token.is_empty() => Ok(Step::Session(Secret::new(token))),
            _ => Err("el core no devolvió una sesión local válida".to_owned()),
        }
    }

    async fn upgrade(
        &mut self,
        state: &JsValue,
        identity: &JsValue,
        upgrading: &mut dyn Upgrading,
    ) -> Result<(), String> {
        let unproven = || "No se pudo verificar la actualización".to_owned();
        let mut mac = Hmac::<Sha256>::new_from_slice(self.bootstrap.expose().as_bytes())
            .map_err(|_| unproven())?;
        mac.update(hub_js::stringify(state).as_bytes());
        let proof = format!("{:x}", mac.finalize().into_bytes());
        if text(identity.get("proof")) != Some(proof) {
            return Err(unproven());
        }
        let status: UpgradeStatus =
            serde_json::from_value(state.to_serde()).map_err(|_| unproven())?;
        let next = format!("{}/{}", status.pid, status.revision);
        if self.revision != next {
            self.deadline = Instant::now() + self.limit;
            self.revision = next;
        }
        let stuck = status.error.clone().filter(|error| !error.is_empty());
        self.last_error = stuck
            .clone()
            .unwrap_or_else(|| "La actualización dejó de avanzar".to_owned());
        upgrading.show(status).await?;
        if stuck.is_some() {
            self.deadline = Instant::now() + self.limit;
        }
        Ok(())
    }
}

/// Status and body, both within the time.
async fn answer(
    request: reqwest::RequestBuilder,
    until: Instant,
) -> Result<(reqwest::StatusCode, String), String> {
    let whole = async {
        let response = request.send().await?;
        let status = response.status();
        Ok::<_, reqwest::Error>((status, response.text().await?))
    };
    match timeout_at(until, whole).await {
        Ok(answered) => answered.map_err(|error| http::failure(&error)),
        Err(_) => Err(http::TIMED_OUT.to_owned()),
    }
}

fn text(value: Option<&JsValue>) -> Option<String> {
    Some(value?.as_str_units()?.to_string_lossy())
}

fn truthy(value: &JsValue) -> bool {
    match value.to_serde() {
        Value::Null => false,
        Value::Bool(flag) => flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Whether the one that listens is a core of the hub.
pub async fn answers_as_hub(base_url: &str) -> bool {
    let Ok(client) = http::client() else {
        return false;
    };
    let request = client.get(format!("{base_url}/health"));
    let until = Instant::now() + Duration::from_millis(1500);
    match answer(request, until).await {
        Ok((status, body)) if status.is_success() => hub_js::parse(&body)
            .is_ok_and(|identity| text(identity.get("service")) == Some(SERVICE.to_owned())),
        _ => false,
    }
}

/// One request of the desktop to the core, with its session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub path: String,
    pub method: Method,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
    pub status: u16,
    pub body: String,
}

impl Answered {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub trait Core: Send + Sync {
    /// An error means that there was no answer.
    fn call(&self, call: Call) -> BoxFuture<'_, Result<Answered, String>>;
}

/// Gets a new session, as `waitForDesktopSession` does.
pub type Login = Arc<dyn Fn() -> BoxFuture<'static, Result<Secret, String>> + Send + Sync>;

/// `coreFetch`: the calls with the session, which is asked again when the core refuses it.
pub struct SessionCore {
    base_url: String,
    client: reqwest::Client,
    token: Mutex<Option<Secret>>,
    login: Login,
}

impl SessionCore {
    pub fn new(base_url: String, token: Option<Secret>, login: Login) -> Result<Self, String> {
        Ok(Self {
            base_url,
            client: http::client()?,
            token: Mutex::new(token),
            login,
        })
    }

    /// The same with a client already made and no session yet.
    pub fn with_client(base_url: String, client: reqwest::Client, login: Login) -> Self {
        Self {
            base_url,
            client,
            token: Mutex::new(None),
            login,
        }
    }

    /// Keeps a session obtained elsewhere.
    pub fn adopt(&self, token: Secret) {
        *lock(&self.token) = Some(token);
    }

    /// The session in use, asking for one when there is none.
    pub async fn token(&self) -> Result<Secret, String> {
        let known = lock(&self.token)
            .as_ref()
            .map(|token| Secret::new(token.expose()));
        match known {
            Some(token) => Ok(token),
            None => self.renew_token().await,
        }
    }

    pub async fn renew_token(&self) -> Result<Secret, String> {
        self.renew().await.map(Secret::new)
    }

    async fn renew(&self) -> Result<String, String> {
        let token = (self.login)().await?;
        let value = token.expose().to_owned();
        *lock(&self.token) = Some(token);
        Ok(value)
    }

    async fn send(&self, call: &Call, token: &str) -> Result<Answered, String> {
        let url = format!("{}{}", self.base_url, call.path);
        let mut request = self.client.request(call.method.clone(), url);
        for (name, value) in &call.headers {
            request = request.header(*name, value);
        }
        if let Some(body) = &call.body {
            request = request.body(body.clone());
        }
        let request = request.bearer_auth(token);
        let (status, body) = answer(request, Instant::now() + CALL_LIMIT).await?;
        Ok(Answered {
            status: status.as_u16(),
            body,
        })
    }
}

impl Core for SessionCore {
    fn call(&self, call: Call) -> BoxFuture<'_, Result<Answered, String>> {
        Box::pin(async move {
            let known = lock(&self.token)
                .as_ref()
                .map(|token| token.expose().to_owned());
            let token = match known {
                Some(token) => token,
                None => self.renew().await?,
            };
            let answered = self.send(&call, &token).await?;
            if answered.status != 401 {
                return Ok(answered);
            }
            let token = self.renew().await?;
            self.send(&call, &token).await
        })
    }
}

impl Files for SessionCore {
    /// As long as it takes: a file may be large.
    fn file(&self, path: String) -> BoxFuture<'_, Result<File, String>> {
        Box::pin(async move {
            let known = lock(&self.token)
                .as_ref()
                .map(|token| token.expose().to_owned());
            let token = match known {
                Some(token) => token,
                None => self.renew().await?,
            };
            let url = format!("{}{path}", self.base_url);
            let get = |token: &str| self.client.get(&url).bearer_auth(token).send();
            let failed = |error: reqwest::Error| http::failure(&error);
            let mut response = get(&token).await.map_err(failed)?;
            if response.status().as_u16() == 401 {
                response = get(&self.renew().await?).await.map_err(failed)?;
            }
            let disposition = response.headers().get("content-disposition");
            let disposition = disposition.and_then(|value| Some(value.to_str().ok()?.to_owned()));
            Ok(File {
                status: response.status().as_u16(),
                disposition,
                data: response.bytes().await.map_err(failed)?.into(),
            })
        })
    }
}
