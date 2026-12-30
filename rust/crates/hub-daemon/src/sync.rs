//! The client of the control plane and the degraded mode (`sync.ts`): without an answer the last
//! snapshot on disk keeps being served. Only the digest of a tool call ever travels.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_js::JsValue;
use hub_mcp::network;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Method, Response};

use crate::js::{coerce, field, object, text};
use crate::state::DaemonState;

pub const DEFAULT_MAX_ATTEMPTS: u32 = 5;
pub const DEFAULT_REPORT_QUEUE: usize = 512;
const DEFAULT_TIMEOUT: f64 = 40.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The token is useless: retrying cannot help.
    Auth,
    /// The resource does not exist for this token.
    NotFound,
    /// Network, timeout or a 5xx: the only failure that is retried.
    Transient,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlPlaneError {
    pub kind: Kind,
    pub status: u16,
    pub message: String,
}

impl ControlPlaneError {
    fn new(kind: Kind, status: u16, message: impl Into<String>) -> Self {
        Self {
            kind,
            status,
            message: message.into(),
        }
    }

    fn rejected(message: &str) -> Self {
        Self::new(Kind::Rejected, 0, message)
    }
}

impl std::fmt::Display for ControlPlaneError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ControlPlaneError {}

/// Exponential wait with full jitter, so that daemons do not return all at once.
#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    pub base: f64,
    pub factor: f64,
    pub maximum: f64,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            base: 1.0,
            factor: 2.0,
            maximum: 60.0,
        }
    }
}

impl Backoff {
    /// The most attempt `attempt`, counted from 1, may wait.
    pub fn ceiling(&self, attempt: u32) -> f64 {
        let power = i32::try_from(attempt.saturating_sub(1)).unwrap_or(i32::MAX);
        self.maximum.min(self.base * self.factor.powi(power))
    }

    pub fn delay(&self, attempt: u32) -> Duration {
        let mut bytes = [0; 4];
        // Without a source of randomness the wait is half of the ceiling.
        let part = match getrandom::fill(&mut bytes) {
            Ok(()) => f64::from(u32::from_le_bytes(bytes)) / f64::from(u32::MAX),
            Err(_) => 0.5,
        };
        Duration::try_from_secs_f64(self.ceiling(attempt) * part).unwrap_or_default()
    }
}

fn http() -> Result<Client, ControlPlaneError> {
    network::remote_client()
        .map_err(|_| ControlPlaneError::rejected("no se pudo preparar el cliente HTTP"))
}

/// The answer within `limit`; a failure is described as `fetch` describes it.
async fn send(request: reqwest::RequestBuilder, limit: Duration) -> Result<Response, &'static str> {
    match tokio::time::timeout(limit, request.send()).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(_)) => Err("TypeError: fetch failed"),
        Err(_) => Err("AbortError: This operation was aborted"),
    }
}

async fn body(response: Response) -> Option<JsValue> {
    let bytes = response.bytes().await.ok()?;
    hub_js::parse(&String::from_utf8_lossy(&bytes)).ok()
}

/// The first 200 UTF-16 units.
fn shortened(value: &str) -> String {
    let units: Vec<u16> = value.encode_utf16().take(200).collect();
    String::from_utf16_lossy(&units)
}

/// The response of a 4xx as an error; anything else passes.
async fn checked(response: Response) -> Result<Response, ControlPlaneError> {
    let status = response.status().as_u16();
    if !(400..500).contains(&status) {
        return Ok(response);
    }
    // A body that is not JSON is already consumed, and leaves no detail.
    let detail = body(response).await.map_or_else(String::new, |payload| {
        shortened(&match payload.get("detail") {
            Some(detail) => coerce(detail),
            None => hub_js::stringify(&payload),
        })
    });
    Err(match status {
        401 | 403 => ControlPlaneError::new(
            Kind::Auth,
            status,
            format!("el control plane rechazó las credenciales ({status}): {detail}"),
        ),
        404 => ControlPlaneError::new(
            Kind::NotFound,
            status,
            format!("el control plane no encontró el recurso: {detail}"),
        ),
        _ => ControlPlaneError::new(
            Kind::Rejected,
            status,
            format!("el control plane rechazó el pedido ({status}): {detail}"),
        ),
    })
}

fn server_error(status: u16) -> ControlPlaneError {
    ControlPlaneError::new(
        Kind::Transient,
        status,
        format!("el control plane respondió {status}"),
    )
}

async fn record(response: Response) -> Result<JsValue, ControlPlaneError> {
    match body(response).await {
        None => Err(ControlPlaneError::rejected(
            "el control plane devolvió una respuesta que no es JSON",
        )),
        Some(payload @ JsValue::Object(_)) => Ok(payload),
        Some(_) => Err(ControlPlaneError::rejected(
            "el control plane devolvió una respuesta con forma inesperada",
        )),
    }
}

/// What `POST /sync/report` may carry; an absent field means no news.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub listed_hash: Option<String>,
    pub connected: Option<bool>,
    pub drift_detected: Option<bool>,
    pub drift_detail: Option<String>,
    pub synced_hash: Option<String>,
    pub account_skills: Option<JsValue>,
    pub unmanaged: Option<JsValue>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExternalSkillsOutcome {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
    /// Slug and reason.
    pub skipped: Vec<(String, String)>,
}

#[derive(Default)]
struct Call {
    params: Vec<(&'static str, String)>,
    json: Option<JsValue>,
    timeout: Option<f64>,
    once: bool,
}

/// Speaks to the control plane with the opaque token of the machine. It does not touch the disk.
pub struct SyncClient {
    api_base: String,
    token: String,
    client: Client,
    pub timeout: f64,
    pub max_attempts: u32,
    pub backoff: Backoff,
}

impl SyncClient {
    pub fn new(api_base: &str, token: impl Into<String>) -> Result<Self, ControlPlaneError> {
        Ok(Self {
            api_base: api_base.trim_end_matches('/').to_owned(),
            token: token.into(),
            client: http()?,
            timeout: DEFAULT_TIMEOUT,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            backoff: Backoff::default(),
        })
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        call: Call,
    ) -> Result<Response, ControlPlaneError> {
        let mut url = format!("{}{path}", self.api_base);
        if !call.params.is_empty() {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&call.params)
                .finish();
            url = format!("{url}?{query}");
        }
        let attempts = if call.once {
            1
        } else {
            self.max_attempts.max(1)
        };
        let limit =
            Duration::try_from_secs_f64(call.timeout.unwrap_or(self.timeout)).unwrap_or_default();
        let json = call.json.as_ref().map(hub_js::stringify);
        let mut last = ControlPlaneError::new(Kind::Transient, 0, "el control plane no contestó");
        for attempt in 1..=attempts {
            let mut request = self
                .client
                .request(method.clone(), &url)
                .header(AUTHORIZATION, format!("Bearer {}", self.token))
                .header(ACCEPT, "application/json");
            if let Some(json) = &json {
                request = request
                    .header(CONTENT_TYPE, "application/json")
                    .body(json.clone());
            }
            match send(request, limit).await {
                Ok(response) if response.status().as_u16() >= 500 => {
                    last = server_error(response.status().as_u16());
                }
                Ok(response) => return checked(response).await,
                Err(reason) => {
                    last = ControlPlaneError::new(
                        Kind::Transient,
                        0,
                        format!("no se pudo contactar al control plane: {reason}"),
                    );
                }
            }
            if attempt < attempts {
                tokio::time::sleep(self.backoff.delay(attempt)).await;
            }
        }
        Err(last)
    }

    /// `GET /sync/bootstrap`: who this machine is and which agents it drives.
    pub async fn bootstrap(&self) -> Result<JsValue, ControlPlaneError> {
        record(
            self.request(Method::GET, "/sync/bootstrap", Call::default())
                .await?,
        )
        .await
    }

    /// `POST /machines/{id}/agents`: declares the clients found on the machine.
    pub async fn register_agents(
        &self,
        machine_id: &str,
        agents: &[JsValue],
    ) -> Result<Vec<JsValue>, ControlPlaneError> {
        let call = Call {
            json: Some(object([("agents", JsValue::Array(agents.to_vec()))])),
            ..Call::default()
        };
        let path = format!("/machines/{machine_id}/agents");
        match body(self.request(Method::POST, &path, call).await?).await {
            Some(JsValue::Array(items)) => Ok(items),
            Some(_) => Ok(Vec::new()),
            None => Err(ControlPlaneError::rejected(
                "el control plane devolvió una respuesta que no es JSON",
            )),
        }
    }

    /// `GET /sync/snapshot/{id}`; `None` when the hash did not change (304). `wait` asks for a
    /// long poll.
    pub async fn fetch_snapshot(
        &self,
        agent_id: &str,
        known_hash: &str,
        wait: i64,
    ) -> Result<Option<JsValue>, ControlPlaneError> {
        let mut params = Vec::new();
        if !known_hash.is_empty() {
            params.push(("known_hash", known_hash.to_owned()));
        }
        if wait != 0 {
            params.push(("wait", wait.to_string()));
        }
        let call = Call {
            params,
            timeout: Some(self.timeout + wait as f64),
            ..Call::default()
        };
        let path = format!("/sync/snapshot/{agent_id}");
        let response = self.request(Method::GET, &path, call).await?;
        if response.status().as_u16() == 304 {
            return Ok(None);
        }
        record(response).await.map(Some)
    }

    pub async fn report(&self, agent_id: &str, report: Report) -> Result<(), ControlPlaneError> {
        let fields = [
            ("agent_id", Some(text(agent_id))),
            ("listed_hash", report.listed_hash.as_deref().map(text)),
            ("connected", report.connected.map(JsValue::Bool)),
            ("drift_detected", report.drift_detected.map(JsValue::Bool)),
            ("drift_detail", report.drift_detail.as_deref().map(text)),
            ("synced_hash", report.synced_hash.as_deref().map(text)),
            ("account_skills", report.account_skills),
            ("unmanaged", report.unmanaged),
        ];
        let body = fields
            .into_iter()
            .filter_map(|(key, value)| Some((key.into(), value?)))
            .collect();
        let call = Call {
            json: Some(JsValue::Object(body)),
            ..Call::default()
        };
        self.request(Method::POST, "/sync/report", call).await?;
        Ok(())
    }

    /// `PUT /sync/external-skills`: the whole library of skills of this machine.
    pub async fn put_external_skills(
        &self,
        skills: &[JsValue],
    ) -> Result<ExternalSkillsOutcome, ControlPlaneError> {
        let call = Call {
            json: Some(object([("skills", JsValue::Array(skills.to_vec()))])),
            ..Call::default()
        };
        let data = record(
            self.request(Method::PUT, "/sync/external-skills", call)
                .await?,
        )
        .await?;
        let names = |key: &str| crate::js::strings(data.get(key));
        let skipped = match data.get("skipped") {
            Some(JsValue::Array(items)) => items
                .iter()
                .map(|item| (field(item, "slug"), field(item, "reason")))
                .collect(),
            _ => Vec::new(),
        };
        Ok(ExternalSkillsOutcome {
            created: names("created"),
            updated: names("updated"),
            removed: names("removed"),
            skipped,
        })
    }

    /// `POST /sync/tool-call`, without retries.
    pub async fn report_tool_call(&self, call_record: JsValue) -> Result<(), ControlPlaneError> {
        let call = Call {
            json: Some(call_record),
            once: true,
            ..Call::default()
        };
        self.request(Method::POST, "/sync/tool-call", call).await?;
        Ok(())
    }

    /// `GET /policy/explain`: why a resource is or is not available.
    pub async fn explain(
        &self,
        agent_id: &str,
        resource_type: &str,
        resource_id: &str,
    ) -> Result<JsValue, ControlPlaneError> {
        let call = Call {
            params: vec![
                ("agent_id", agent_id.to_owned()),
                ("resource_type", resource_type.to_owned()),
                ("resource_id", resource_id.to_owned()),
            ],
            once: true,
            ..Call::default()
        };
        record(self.request(Method::GET, "/policy/explain", call).await?).await
    }
}

/// Where the snapshot being served came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    ControlPlane,
    NotModified,
    Disk,
    Missing,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ControlPlane => "control_plane",
            Self::NotModified => "not_modified",
            Self::Disk => "disk",
            Self::Missing => "missing",
        }
    }
}

#[derive(Debug)]
pub struct SyncOutcome {
    pub agent_id: String,
    pub source: Source,
    pub snapshot: Option<JsValue>,
    pub error: String,
}

impl SyncOutcome {
    pub fn degraded(&self) -> bool {
        matches!(self.source, Source::Disk | Source::Missing)
    }

    pub fn changed(&self) -> bool {
        self.source == Source::ControlPlane
    }

    pub fn describe(&self) -> String {
        match self.source {
            Source::ControlPlane => "snapshot nuevo del control plane".into(),
            Source::NotModified => "sin cambios (304)".into(),
            Source::Disk => format!(
                "modo degradado: se sirve el snapshot en disco ({})",
                self.error
            ),
            Source::Missing => format!(
                "sin snapshot: el control plane no contesta y no hay copia local ({})",
                self.error
            ),
        }
    }
}

/// Brings snapshots and keeps them, falling back to the disk.
pub struct SnapshotSync {
    client: Arc<SyncClient>,
    state: Arc<DaemonState>,
    pub poll_seconds: i64,
    degraded: Mutex<BTreeMap<String, String>>,
}

impl SnapshotSync {
    pub fn new(client: Arc<SyncClient>, state: Arc<DaemonState>) -> Self {
        Self {
            client,
            state,
            poll_seconds: 25,
            degraded: Mutex::default(),
        }
    }

    fn degraded(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        self.degraded.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Agents served from disk today, with the reason.
    pub fn degraded_agents(&self) -> BTreeMap<String, String> {
        self.degraded().clone()
    }

    /// One round of one agent. A failure of the hub is an outcome, not an error.
    pub async fn refresh(
        &self,
        agent_id: &str,
        wait: Option<i64>,
    ) -> Result<SyncOutcome, crate::Error> {
        let known = self.state.known_hash(agent_id);
        let wait = wait.unwrap_or(self.poll_seconds);
        let outcome = |source, snapshot, error| SyncOutcome {
            agent_id: agent_id.to_owned(),
            source,
            snapshot,
            error,
        };
        let payload = match self.client.fetch_snapshot(agent_id, &known, wait).await {
            Ok(payload) => payload,
            Err(failure) => {
                let reason = failure.message;
                self.degraded().insert(agent_id.to_owned(), reason.clone());
                let cached = self.state.load_snapshot(agent_id);
                let source = match cached {
                    Some(_) => Source::Disk,
                    None => Source::Missing,
                };
                return Ok(outcome(source, cached, reason));
            }
        };
        self.degraded().remove(agent_id);
        let Some(payload) = payload else {
            let cached = self.state.load_snapshot(agent_id);
            return Ok(outcome(Source::NotModified, cached, String::new()));
        };
        // Saved before it is returned: a daemon that dies here restarts from the new one.
        self.state.save_snapshot(&payload)?;
        Ok(outcome(Source::ControlPlane, Some(payload), String::new()))
    }

    /// The loop of one agent until `stop` is true, waiting longer while the hub fails.
    pub async fn watch<F: Future<Output = ()>>(
        &self,
        agent_id: &str,
        mut on_snapshot: impl FnMut(SyncOutcome) -> F,
        stop: &tokio::sync::watch::Receiver<bool>,
        max_cycles: u32,
    ) -> Result<(), crate::Error> {
        let (mut cycles, mut failures) = (0, 0);
        while !*stop.borrow() {
            let outcome = self.refresh(agent_id, None).await?;
            let degraded = outcome.degraded();
            on_snapshot(outcome).await;
            if degraded {
                failures += 1;
                tokio::time::sleep(self.client.backoff.delay(failures)).await;
            } else {
                failures = 0;
            }
            cycles += 1;
            if max_cycles != 0 && cycles >= max_cycles {
                break;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Queue {
    records: VecDeque<JsValue>,
    draining: bool,
    closed: bool,
    dropped: u64,
}

/// Reports tool calls without making the client wait. A full queue drops its oldest report.
pub struct ToolCallForwarder {
    client: Arc<SyncClient>,
    max_queue: usize,
    queue: Arc<Mutex<Queue>>,
}

fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ToolCallForwarder {
    pub fn new(client: Arc<SyncClient>, max_queue: usize) -> Self {
        Self {
            client,
            max_queue,
            queue: Arc::default(),
        }
    }

    pub fn dropped(&self) -> u64 {
        lock(&self.queue).dropped
    }

    /// Returns at once. Needs a running tokio runtime.
    pub fn enqueue(&self, record: JsValue) {
        {
            let mut queue = lock(&self.queue);
            if queue.records.len() >= self.max_queue {
                queue.records.pop_front();
                queue.dropped += 1;
            }
            queue.records.push_back(record);
            if queue.draining {
                return;
            }
            queue.draining = true;
        }
        let (client, shared) = (Arc::clone(&self.client), Arc::clone(&self.queue));
        tokio::spawn(async move {
            loop {
                let next = {
                    let mut queue = lock(&shared);
                    let next = queue.records.pop_front();
                    queue.draining = next.is_some();
                    next
                };
                let Some(record) = next else {
                    return;
                };
                // Best effort: a report never stops the tool.
                let _ = client.report_tool_call(record).await;
            }
        });
    }

    /// Waits up to `limit` for the queue to empty, once.
    pub async fn close(&self, limit: Duration) {
        if std::mem::replace(&mut lock(&self.queue).closed, true) {
            return;
        }
        let deadline = tokio::time::Instant::now() + limit;
        while {
            let queue = lock(&self.queue);
            !queue.records.is_empty() || queue.draining
        } && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// The machine and its opaque token.
pub struct Enrollment {
    pub machine: JsValue,
    pub token: String,
}

/// The token is left out.
impl std::fmt::Debug for Enrollment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Enrollment")
            .field("machine", &self.machine)
            .field("token", &"<redacted>")
            .finish()
    }
}

async fn direct(request: reqwest::RequestBuilder) -> Result<Response, ControlPlaneError> {
    let response = request
        .send()
        .await
        .map_err(|_| ControlPlaneError::new(Kind::Transient, 0, "TypeError: fetch failed"))?;
    let response = checked(response).await?;
    match response.status().as_u16() {
        status if status >= 500 => Err(server_error(status)),
        _ => Ok(response),
    }
}

/// Enrolls with the credentials of the person. The console session stays in memory; only the
/// machine token is meant to be stored.
pub async fn enroll_machine(
    api_base: &str,
    email: &str,
    password: &str,
    hostname: &str,
    os_name: &str,
    daemon_version: &str,
) -> Result<Enrollment, ControlPlaneError> {
    let base = api_base.trim_end_matches('/');
    let credentials = object([("email", text(email)), ("password", text(password))]);
    let request = http()?
        .post(format!("{base}/auth/login"))
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .body(hub_js::stringify(&credentials));
    let login = request
        .send()
        .await
        .map_err(|_| ControlPlaneError::new(Kind::Transient, 0, "TypeError: fetch failed"))?;
    if login.status().as_u16() == 401 {
        return Err(ControlPlaneError::new(
            Kind::Auth,
            401,
            "el correo o la contraseña no son válidos",
        ));
    }
    let login = checked(login).await?;
    if login.status().as_u16() >= 500 {
        return Err(server_error(login.status().as_u16()));
    }
    let token = field(&record(login).await?, "access_token");
    if token.is_empty() {
        return Err(ControlPlaneError::rejected(
            "el control plane no devolvió un token de sesión",
        ));
    }
    enroll_with_session(base, &token, hostname, os_name, daemon_version).await
}

/// The session of the local owner, from the ephemeral secret the desktop app passes down.
/// Returns the access token and the user.
pub async fn desktop_session(
    api_base: &str,
    bootstrap_token: &str,
) -> Result<(String, JsValue), ControlPlaneError> {
    if bootstrap_token.is_empty() {
        return Err(ControlPlaneError::new(
            Kind::Auth,
            0,
            "falta el bootstrap del escritorio",
        ));
    }
    let base = api_base.trim_end_matches('/');
    let request = http()?
        .post(format!("{base}/auth/desktop-session"))
        .header(AUTHORIZATION, format!("Bearer {bootstrap_token}"))
        .header(ACCEPT, "application/json");
    let payload = record(direct(request).await?).await?;
    let token = field(&payload, "access_token");
    let user = payload.get("user").cloned().unwrap_or(JsValue::Null);
    if token.is_empty() || field(&user, "email").is_empty() {
        return Err(ControlPlaneError::rejected(
            "la sesión local vino incompleta",
        ));
    }
    Ok((token, user))
}

/// Enrolls with a console session already at hand.
pub async fn enroll_with_session(
    api_base: &str,
    access_token: &str,
    hostname: &str,
    os_name: &str,
    daemon_version: &str,
) -> Result<Enrollment, ControlPlaneError> {
    let base = api_base.trim_end_matches('/');
    let machine = object([
        ("hostname", text(hostname)),
        ("os", text(os_name)),
        ("daemon_version", text(daemon_version)),
    ]);
    let request = http()?
        .post(format!("{base}/machines/enroll"))
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {access_token}"))
        .body(hub_js::stringify(&machine));
    let payload = record(direct(request).await?).await?;
    let token = field(&payload, "token");
    let machine = payload.get("machine").cloned().unwrap_or(JsValue::Null);
    if token.is_empty() || field(&machine, "id").is_empty() {
        return Err(ControlPlaneError::rejected(
            "la respuesta de enrolamiento vino incompleta",
        ));
    }
    Ok(Enrollment { machine, token })
}
