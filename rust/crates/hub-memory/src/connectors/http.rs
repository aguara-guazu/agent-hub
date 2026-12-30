//! Requests to Google, Notion, Slack and Jira.

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_store::Secret;
use regress::Regex;
use url::Url;

use crate::cancel::Cancel;
use crate::data::{string, truthy};
use crate::module::{JobFailure, Reply};

/// Google limits a person and a project with 403 and one of these reasons, not only with 429.
const LIMITED: [&str; 6] = [
    "rateLimitExceeded",
    "userRateLimitExceeded",
    "quotaExceeded",
    "RATE_LIMIT_EXCEEDED",
    "RESOURCE_EXHAUSTED",
    "rate_limited",
];
const DISABLED_API: [&str; 2] = ["SERVICE_DISABLED", "accessNotConfigured"];
const MAX_WAITS: u32 = 4;
const PATIENCE: Duration = Duration::from_secs(45);

static CONSOLE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^https://console\.(developers|cloud)\.google\.com/[\w./?=&%-]{1,400}$").ok()
});
static SERVICE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9.-]{1,100}\.googleapis\.com$").ok());

/// A request carries credentials: a redirection fails instead of taking them elsewhere.
#[derive(Clone)]
pub struct WebRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    /// Sent as JSON, with its `Content-Type`.
    pub body: Option<JsValue>,
    pub timeout: Duration,
}

/// The headers hold credentials.
impl fmt::Debug for WebRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} {}", self.method, self.url)
    }
}

#[derive(Clone, Debug, Default)]
pub struct WebAnswer {
    pub status: u16,
    /// Lowercase names.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl WebAnswer {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(key, _)| key == name);
        found.map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> Result<JsValue, JobFailure> {
        let text = String::from_utf8_lossy(&self.body);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        hub_js::parse(text).map_err(|error| JobFailure {
            diagnostic: Some(error.to_string()),
            ..JobFailure::default()
        })
    }
}

/// The way out to the providers.
pub trait Web: Send + Sync {
    /// Fails without an answer: no network, too long, a redirection.
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure>;

    /// `POST` of `application/x-www-form-urlencoded` fields, for the token endpoints of OAuth.
    /// The fields hold credentials; a redirection fails, as in [`Web::send`].
    fn form<'a>(
        &'a self,
        _url: &'a str,
        _fields: Vec<(&'static str, Secret<String>)>,
        _timeout: Duration,
    ) -> Reply<'a, WebAnswer, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
}

/// A bearer that is renewed. It is asked for on every attempt, also after waiting for quota.
pub trait Bearer: Send + Sync {
    /// `rejected` is the token the provider has just refused.
    fn token<'a>(&'a self, rejected: Option<&'a str>) -> Reply<'a, Secret<String>, JobFailure>;
}

/// The headers that identify a request.
#[derive(Clone, Copy)]
pub enum Login<'a> {
    Headers(&'a [(&'static str, String)]),
    Bearer(&'a dyn Bearer),
}

/// The cause a machine can read, of Google (`error.errors[].reason`, `error.details[].reason`,
/// `error.status`) or of Notion (`code`).
#[derive(Default)]
struct Detail {
    reason: String,
    /// The Google service that is not enabled, and where to enable it.
    service: Option<String>,
    console: Option<String>,
}

fn items<'a>(value: Option<&'a JsValue>, key: &str) -> &'a [JsValue] {
    match value.and_then(|value| value.get(key)) {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

fn detail(answer: &WebAnswer) -> Detail {
    let Ok(body) = answer.json() else {
        return Detail::default();
    };
    let error = body.get("error");
    let with = |item: &&JsValue| truthy(item.get("reason"));
    let details = items(error, "details");
    let info = details
        .iter()
        .filter_map(|item| item.get("metadata"))
        .find(|metadata| truthy(metadata.get("service")));
    let reason = items(error, "errors")
        .iter()
        .find(with)
        .or_else(|| details.iter().find(with))
        .and_then(|item| item.get("reason"));
    let given = |value: Option<&JsValue>| value.filter(|value| **value != JsValue::Null).cloned();
    let reason = given(reason)
        .or_else(|| given(error.and_then(|error| error.get("status"))))
        .or_else(|| given(body.get("code")));
    let reason = string(reason.as_ref()).unwrap_or_default();
    let known = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let field = |key: &str, form: &Option<Regex>| {
        let value = string(info.and_then(|info| info.get(key)))?;
        let valid = form
            .as_ref()
            .is_some_and(|form| form.find(&value).is_some());
        valid.then_some(value)
    };
    Detail {
        reason: reason.chars().filter(known).take(100).collect(),
        service: field("service", &SERVICE),
        console: field("activationUrl", &CONSOLE),
    }
}

/// What a person reads of an answer that is not good, and whether waiting makes sense.
pub fn refusal(answer: &WebAnswer) -> JobFailure {
    let (status, detail) = (answer.status, detail(answer));
    let reason = detail.reason.as_str();
    let limited = status == 429 || LIMITED.contains(&reason);
    let denied = status == 401 || status == 403;
    let cause = match reason {
        "" => String::new(),
        reason => format!(" ({reason})"),
    };
    let message = if limited {
        format!("La fuente limitó la cantidad de pedidos{cause}; se reintenta más tarde")
    } else if DISABLED_API.contains(&reason) {
        let service = detail.service.as_deref().unwrap_or("una API");
        let console = detail.console.map(|console| format!(": {console}"));
        let console = console.unwrap_or_default();
        format!("Falta habilitar {service} en el proyecto de Google Cloud{console}")
    } else if denied {
        format!("La fuente requiere reconectar la cuenta o revisar permisos{cause}")
    } else {
        format!("La fuente respondió HTTP {status}{cause}")
    };
    let code = match (limited, denied) {
        (true, _) => 503,
        (false, true) => 409,
        (false, false) => 502,
    };
    let mut error = ContractError::new(code, message);
    error.transient = limited;
    let wait = answer.header("retry-after").map(str::trim);
    let wait = wait.and_then(|wait| wait.parse::<f64>().ok());
    let wait = wait.filter(|wait| *wait > 0.0);
    JobFailure {
        retry_after: wait.and_then(|wait| Duration::try_from_secs_f64(wait).ok()),
        ..JobFailure::from(error)
    }
}

/// A request that did not end well. `status` is absent when there was no refusal to read.
pub struct Failed {
    pub status: Option<u16>,
    pub failure: JobFailure,
}

impl From<JobFailure> for Failed {
    fn from(failure: JobFailure) -> Self {
        Self {
            status: None,
            failure,
        }
    }
}

/// `encodeURIComponent`.
pub fn encode_component(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Talks JSON with a provider and waits when it asks to.
#[derive(Clone)]
pub struct ProviderHttp {
    web: Arc<dyn Web>,
    cancel: Cancel,
}

impl ProviderHttp {
    pub fn new(web: Arc<dyn Web>, cancel: Cancel) -> Self {
        Self { web, cancel }
    }

    /// `GET`, or `POST` with a body. A limited request is made again after 1, 2, 4 and 8 seconds,
    /// or after what the provider asks if that is longer.
    pub async fn json(
        &self,
        url: &str,
        headers: &[(&'static str, String)],
        body: Option<&JsValue>,
    ) -> Result<JsValue, JobFailure> {
        self.request(url, Login::Headers(headers), body).await
    }

    /// [`ProviderHttp::json`] with either kind of login. A `GET` refused with 401 is made once
    /// more with a renewed bearer, apart from the attempts for quota.
    pub async fn request(
        &self,
        url: &str,
        login: Login<'_>,
        body: Option<&JsValue>,
    ) -> Result<JsValue, JobFailure> {
        let answer = self.exchange(url, login, body).await;
        answer.map_err(|failed| failed.failure)
    }

    /// [`ProviderHttp::request`] keeping the HTTP status of a refusal.
    pub async fn exchange(
        &self,
        url: &str,
        login: Login<'_>,
        body: Option<&JsValue>,
    ) -> Result<JsValue, Failed> {
        let mut attempt = 0;
        let mut rejected: Option<Secret<String>> = None;
        let mut renewed = false;
        loop {
            if self.cancel.is_cancelled() {
                return Err(JobFailure::default().into());
            }
            let (headers, token) = match login {
                Login::Headers(headers) => (headers.to_vec(), None),
                Login::Bearer(bearer) => {
                    let refused = rejected.take();
                    let refused = refused.as_ref().map(|token| token.expose().as_str());
                    let token = bearer.token(refused).await?;
                    let value = format!("Bearer {}", token.expose());
                    (vec![("Authorization", value)], Some(token))
                }
            };
            let request = WebRequest {
                method: if body.is_some() { "POST" } else { "GET" },
                url: url.to_owned(),
                headers,
                body: body.cloned(),
                timeout: PATIENCE,
            };
            let answer = self.cancel.or(self.web.send(request)).await;
            let answer = answer.ok_or_else(JobFailure::default)??;
            if answer.ok() {
                return Ok(answer.json()?);
            }
            if answer.status == 401 && body.is_none() && !renewed && token.is_some() {
                rejected = token;
                renewed = true;
                continue;
            }
            let failure = refusal(&answer);
            let again = failure.error.as_ref().is_some_and(|error| error.transient);
            if !again || attempt >= MAX_WAITS {
                let status = Some(answer.status);
                return Err(Failed { status, failure });
            }
            let own = Duration::from_secs(1 << attempt);
            let wait = failure.retry_after.unwrap_or_default().max(own);
            let wait = tokio::time::sleep(wait + jitter());
            self.cancel.or(wait).await.ok_or_else(JobFailure::default)?;
            attempt += 1;
        }
    }
}

/// The rows under `field` of a listing that continues with `nextPageToken`.
pub struct Pages<'a> {
    http: &'a ProviderHttp,
    initial: String,
    login: Login<'a>,
    field: &'static str,
    token: String,
    seen: HashSet<String>,
    done: bool,
}

impl<'a> Pages<'a> {
    pub fn new(
        http: &'a ProviderHttp,
        initial: impl Into<String>,
        login: Login<'a>,
        field: &'static str,
    ) -> Self {
        Self {
            http,
            initial: initial.into(),
            login,
            field,
            token: String::new(),
            seen: HashSet::new(),
            done: false,
        }
    }

    /// The rows of the next page; `None` after the last one. A repeated cursor fails only once the
    /// rows that came with it were handed over.
    pub async fn next(&mut self) -> Result<Option<Vec<JsValue>>, JobFailure> {
        if self.done {
            return Ok(None);
        }
        if !self.token.is_empty() && !self.seen.insert(self.token.clone()) {
            let message = "La fuente repitió un cursor de paginación";
            return Err(ContractError::new(502, message).into());
        }
        let url = page_url(&self.initial, &self.token)?;
        let page = self.http.request(&url, self.login, None).await?;
        self.token = string(page.get("nextPageToken")).unwrap_or_default();
        self.done = self.token.is_empty();
        Ok(Some(match page.get(self.field) {
            Some(JsValue::Array(rows)) => rows.clone(),
            _ => Vec::new(),
        }))
    }
}

/// `url.searchParams.set('pageToken', token)`.
fn page_url(initial: &str, token: &str) -> Result<String, JobFailure> {
    let mut url = Url::parse(initial).map_err(|_| ContractError::internal())?;
    if !token.is_empty() {
        let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        let mut placed = false;
        let mut query = url.query_pairs_mut();
        query.clear();
        for (key, value) in &pairs {
            if key != "pageToken" {
                query.append_pair(key, value);
            } else if !placed {
                query.append_pair(key, token);
                placed = true;
            }
        }
        if !placed {
            query.append_pair("pageToken", token);
        }
    }
    Ok(url.into())
}

/// Up to half a second, so that several do not come back at once.
fn jitter() -> Duration {
    let random = uuid::Uuid::new_v4().as_u128() % 500;
    Duration::from_millis(u64::try_from(random).unwrap_or_default())
}

/// The text of a Notion property or of a Jira document.
pub fn rich_text(value: Option<&JsValue>) -> String {
    let row = match value {
        Some(JsValue::Array(items)) => {
            return items.iter().map(|item| rich_text(Some(item))).collect();
        }
        Some(row @ JsValue::Object(_)) => row,
        _ => return String::new(),
    };
    if let Some(text) = string(row.get("plain_text")).or_else(|| string(row.get("text"))) {
        return text;
    }
    let content = row.get("text").and_then(|text| text.get("content"));
    if truthy(content) {
        return string(content).unwrap_or_default();
    }
    let mut text = rich_text(row.get("content"));
    let kind = string(row.get("type")).unwrap_or_default();
    if ["paragraph", "heading", "listItem", "hardBreak"].contains(&kind.as_str()) {
        text.push('\n');
    }
    text
}
