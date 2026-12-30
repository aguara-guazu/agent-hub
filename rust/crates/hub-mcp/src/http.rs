//! The streamable HTTP client transport, as `client/streamableHttp.js`.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hub_contracts::Secret;
use hub_js::JsValue;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, WWW_AUTHENTICATE};
use reqwest::{Client, Method, Response, StatusCode, Url};
use tokio::sync::mpsc;

use crate::jsonrpc::{Message, RequestId};
use crate::network::{self, FetchError, Follow, Outbound, Reply, SESSION_HEADER};
use crate::peer::CHANNEL_CAPACITY;
use crate::sse::{Event, Parser};
use crate::transport::{Channels, Incoming, TransportError};

const VERSION_HEADER: &str = "mcp-protocol-version";
/// Largest body read as a whole.
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

const FIRST_RECONNECT_DELAY_MS: f64 = 1000.0;
const MAX_RECONNECT_DELAY_MS: f64 = 30_000.0;
const RECONNECT_GROWTH: f64 = 1.5;
const MAX_RECONNECT_ATTEMPTS: u32 = 2;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Credentials of a server that authenticates with OAuth.
pub trait AuthProvider: Send + Sync {
    fn access_token(&self) -> BoxFuture<'_, Option<Secret>>;

    /// Obtains a usable token after a refusal. `challenge` is `WWW-Authenticate`.
    fn authorize(&self, challenge: Option<String>) -> BoxFuture<'_, Result<(), String>>;
}

/// Waits for a restarting local core. Only requests that were never delivered are sent again.
#[derive(Clone, Copy, Debug)]
pub struct RetryBudget {
    pub max_wait: Duration,
    /// Shorter, so the retries end before the request timeout of a tool call.
    pub call_max_wait: Duration,
}

impl Default for RetryBudget {
    fn default() -> Self {
        Self {
            max_wait: Duration::from_millis(120_000),
            call_max_wait: Duration::from_millis(45_000),
        }
    }
}

pub struct HttpOptions {
    /// From `network::remote_client`, or `loopback_client` with `retry`.
    pub client: Client,
    pub url: String,
    /// Configured headers; they may hold credentials and replace the transport's own.
    pub headers: Vec<(String, Secret)>,
    pub auth: Option<Arc<dyn AuthProvider>>,
    pub retry: Option<RetryBudget>,
}

struct Shared {
    client: Client,
    url: String,
    headers: HeaderMap,
    auth: Option<Arc<dyn AuthProvider>>,
    retry: Option<RetryBudget>,
    session: Mutex<Option<String>>,
    version: Mutex<Option<String>>,
    initialize: Mutex<Option<RequestId>>,
    server_retry: Mutex<Option<u64>>,
    deliver: mpsc::Sender<Incoming>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An invalid configured header, reported without its value.
#[derive(Debug)]
pub struct InvalidHeader(pub String);

impl std::fmt::Display for InvalidHeader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "encabezado HTTP no válido: {}", self.0)
    }
}

impl std::error::Error for InvalidHeader {}

fn configured(headers: &[(String, Secret)]) -> Result<HeaderMap, InvalidHeader> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let invalid = || InvalidHeader(name.clone());
        let header = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        let mut value = HeaderValue::from_str(value.expose()).map_err(|_| invalid())?;
        value.set_sensitive(true);
        map.insert(header, value);
    }
    Ok(map)
}

/// Must be called inside a tokio runtime.
pub fn connect(options: HttpOptions) -> Result<Channels, InvalidHeader> {
    let (outgoing, mut to_send) = mpsc::channel::<Message>(CHANNEL_CAPACITY);
    let (deliver, incoming) = mpsc::channel(CHANNEL_CAPACITY);
    let shared = Arc::new(Shared {
        headers: configured(&options.headers)?,
        client: options.client,
        url: options.url,
        auth: options.auth,
        retry: options.retry,
        session: Mutex::default(),
        version: Mutex::default(),
        initialize: Mutex::default(),
        server_retry: Mutex::default(),
        deliver,
    });
    tokio::spawn(async move {
        while let Some(message) = to_send.recv().await {
            if let Message::Request { id, method, .. } = &message {
                if method == "initialize" {
                    *lock(&shared.initialize) = Some(id.clone());
                }
                spawn_until_closed(&shared, {
                    let shared = Arc::clone(&shared);
                    async move { shared.post(message).await }
                });
            } else {
                // Notifications and responses keep their order with what follows them.
                Arc::clone(&shared).post(message).await;
            }
        }
    });
    Ok(Channels { outgoing, incoming })
}

fn spawn_until_closed(shared: &Shared, work: impl Future<Output = ()> + Send + 'static) {
    let deliver = shared.deliver.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = deliver.closed() => {}
            () = work => {}
        }
    });
}

/// The media type of a `content-type`, without parameters.
fn media_type(response: &Response) -> String {
    header(response, CONTENT_TYPE.as_str())
        .and_then(|value| value.split(';').next().map(str::to_owned))
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn header(response: &Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

async fn body(mut response: Response) -> Result<Vec<u8>, TransportError> {
    let status = Some(response.status().as_u16());
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= MAX_BODY_BYTES => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(Some(_)) => {
                return Err(TransportError::new(
                    status,
                    "la respuesta es demasiado grande",
                ));
            }
            Ok(None) => return Ok(bytes),
            Err(error) => return Err(network(&error)),
        }
    }
}

/// The URL is left out: configured URLs may carry credentials.
fn network(error: &reqwest::Error) -> TransportError {
    let kind = if error.is_timeout() {
        "tiempo de espera agotado"
    } else if error.is_connect() {
        "no se pudo conectar"
    } else {
        "se cortó la conexión"
    };
    TransportError::new(None, format!("fetch failed: {kind}"))
}

fn failed(error: &FetchError) -> TransportError {
    match error {
        FetchError::Transport(error) => network(error),
        FetchError::TooManyRedirects => {
            TransportError::new(None, "fetch failed: demasiadas redirecciones")
        }
        FetchError::InvalidUrl => TransportError::new(None, "fetch failed: la URL no es válida"),
        FetchError::LeftOrigin(target) => TransportError::new(
            None,
            format!("fetch failed: redirección a otro origen rechazada: {target}"),
        ),
    }
}

/// A refusal after a redirect that dropped the credentials. It is not an invitation to authorize:
/// the challenge belongs to another host.
fn refused_elsewhere(reply: &Reply) -> Option<TransportError> {
    let status = reply.response.status().as_u16();
    let target = reply.left_for.as_ref()?;
    matches!(status, 401 | 403).then(|| {
        TransportError::new(
            Some(status),
            format!(
                "el servidor redirigió a otro host, {target}, sin enviar tus encabezados. Configurá esa dirección en el server."
            ),
        )
    })
}

/// Where a dropped stream resumes.
struct Resume {
    token: Option<String>,
    replay: Option<RequestId>,
}

impl Shared {
    async fn request_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let mut put = |name: &'static str, value: &str, sensitive: bool| {
            if let Ok(mut value) = HeaderValue::from_str(value) {
                value.set_sensitive(sensitive);
                headers.insert(name, value);
            }
        };
        if let Some(auth) = &self.auth
            && let Some(token) = auth.access_token().await
        {
            put("authorization", &format!("Bearer {}", token.expose()), true);
        }
        if let Some(session) = lock(&self.session).as_deref() {
            put(SESSION_HEADER, session, false);
        }
        if let Some(version) = lock(&self.version).as_deref() {
            put(VERSION_HEADER, version, false);
        }
        headers
    }

    /// One exchange, repeated while a restarting local core has not taken it. The local core is
    /// never redirected.
    async fn send(
        &self,
        method: Method,
        headers: HeaderMap,
        content: Option<String>,
        call: bool,
    ) -> Result<Reply, TransportError> {
        let url = Url::parse(&self.url)
            .map_err(|_| TransportError::new(None, "fetch failed: la URL no es válida"))?;
        let budget = self.retry.map(|retry| {
            if call {
                retry.call_max_wait
            } else {
                retry.max_wait
            }
        });
        let started = Instant::now();
        let mut backoff = Duration::from_millis(100);
        let follow = if self.retry.is_none() {
            Follow::Any
        } else {
            Follow::None
        };
        loop {
            let request = Outbound {
                method: method.clone(),
                url: url.clone(),
                own: headers.clone(),
                configured: self.headers.clone(),
                home: None,
                body: content.clone(),
            };
            let outcome = network::fetch(&self.client, request, follow).await;
            let Some(budget) = budget else {
                return outcome.map_err(|error| failed(&error));
            };
            match outcome {
                Ok(reply) => {
                    let response = &reply.response;
                    let status = response.status();
                    let upgrading = matches!(status.as_u16(), 503 | 507)
                        && header(response, "x-agenthub-upgrading").as_deref() == Some("1");
                    if upgrading {
                        let message = if status.as_u16() == 507 {
                            "Agent Hub necesita espacio para actualizar tus datos. Liberá espacio y reintentá desde la app."
                        } else {
                            "Agent Hub está actualizando tus datos. Volvé a intentarlo en unos minutos."
                        };
                        return Err(undelivered(message.to_owned()));
                    }
                    let draining = status == StatusCode::SERVICE_UNAVAILABLE
                        && header(response, "x-agenthub-draining").as_deref() == Some("1");
                    if !draining {
                        return Ok(reply);
                    }
                }
                Err(FetchError::Transport(error)) if error.is_connect() => {}
                Err(error) => return Err(failed(&error)),
            }
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                let seconds = (budget.as_millis() + 500) / 1000;
                return Err(undelivered(format!(
                    "el core local no respondió en {seconds} s"
                )));
            }
            tokio::time::sleep(backoff.min(remaining)).await;
            backoff = Duration::from_millis((backoff.as_millis() as f64 * 1.6).round() as u64)
                .min(Duration::from_millis(1000));
        }
    }

    async fn post(self: Arc<Self>, message: Message) {
        let id = match &message {
            Message::Request { id, .. } => Some(id.clone()),
            _ => None,
        };
        let initialized = matches!(
            &message,
            Message::Notification { method, .. } if method == "notifications/initialized"
        );
        match self.exchange(&message).await {
            Ok(()) => {}
            Err(error) => {
                if let Some(id) = id {
                    let _ = self.deliver.send(Incoming::Failed { id, error }).await;
                } else if initialized {
                    // The handshake cannot complete: fail what waits for this connection.
                    let _ = self
                        .deliver
                        .send(Incoming::Failed {
                            id: RequestId::Number(-1.0),
                            error,
                        })
                        .await;
                }
            }
        }
    }

    async fn exchange(self: &Arc<Self>, message: &Message) -> Result<(), TransportError> {
        let content = message.serialize();
        let call = matches!(message, Message::Request { method, .. } if method == "tools/call");
        let mut authorized = false;
        let response = loop {
            let mut headers = self.request_headers().await;
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            headers.insert(
                ACCEPT,
                HeaderValue::from_static("application/json, text/event-stream"),
            );
            let reply = self
                .send(Method::POST, headers, Some(content.clone()), call)
                .await?;
            if let Some(error) = refused_elsewhere(&reply) {
                return Err(error);
            }
            let Reply {
                response, left_for, ..
            } = reply;
            if let Some(session) =
                header(&response, SESSION_HEADER).filter(|x| !x.is_empty() && left_for.is_none())
            {
                *lock(&self.session) = Some(session);
            }
            let status = response.status();
            if status.is_success() {
                break response;
            }
            let refused = status == StatusCode::UNAUTHORIZED
                || (status == StatusCode::FORBIDDEN
                    && header(&response, WWW_AUTHENTICATE.as_str())
                        .is_some_and(|challenge| challenge.contains("insufficient_scope")));
            if let Some(auth) = self.auth.as_ref().filter(|_| refused) {
                if authorized {
                    return Err(TransportError::new(
                        Some(status.as_u16()),
                        "Streamable HTTP error: Server returned 401 after successful authentication",
                    ));
                }
                authorized = true;
                auth.authorize(header(&response, WWW_AUTHENTICATE.as_str()))
                    .await
                    .map_err(|reason| TransportError::new(Some(status.as_u16()), reason))?;
                continue;
            }
            let text = body(response).await.unwrap_or_default();
            return Err(TransportError::new(
                Some(status.as_u16()),
                format!(
                    "Streamable HTTP error: Error POSTing to endpoint: {}",
                    String::from_utf8_lossy(&text)
                ),
            ));
        };
        if response.status() == StatusCode::ACCEPTED {
            if matches!(message, Message::Notification { method, .. } if method == "notifications/initialized")
            {
                let shared = Arc::clone(self);
                spawn_until_closed(self, async move { shared.listen().await });
            }
            return Ok(());
        }
        if !matches!(message, Message::Request { .. }) {
            return Ok(());
        }
        let status = response.status().as_u16();
        match media_type(&response).as_str() {
            "text/event-stream" => {
                if let Some(resume) = self.read_stream(response, false, None).await {
                    self.resume(resume).await;
                }
                Ok(())
            }
            "application/json" => {
                let bytes = body(response).await?;
                let invalid =
                    || TransportError::new(Some(status), "la respuesta no es un mensaje JSON-RPC");
                let value =
                    hub_js::parse(&String::from_utf8_lossy(&bytes)).map_err(|_| invalid())?;
                let values = match value {
                    JsValue::Array(values) => values,
                    value => vec![value],
                };
                let messages = values
                    .into_iter()
                    .map(|value| Message::from_value(value).ok_or_else(invalid))
                    .collect::<Result<Vec<_>, _>>()?;
                for message in messages {
                    self.receive(message).await;
                }
                Ok(())
            }
            other => Err(TransportError::new(
                Some(status),
                format!("Streamable HTTP error: Unexpected content type: {other}"),
            )),
        }
    }

    async fn receive(&self, message: Message) {
        if let Message::Response { id, result } = &message
            && lock(&self.initialize).as_ref() == Some(id)
        {
            *lock(&self.version) = result
                .get("protocolVersion")
                .and_then(JsValue::as_str_units)
                .map(|text| text.to_string_lossy());
        }
        let _ = self.deliver.send(Incoming::Message(message)).await;
    }

    /// The optional stream of server messages. A refusal other than the first is retried.
    async fn listen(self: Arc<Self>) {
        if let Ok(Some(response)) = self.open_stream(None).await
            && let Some(resume) = self.read_stream(response, true, None).await
        {
            self.resume(resume).await;
        }
    }

    /// `None` when the server offers no stream.
    async fn open_stream(&self, token: Option<&str>) -> Result<Option<Response>, TransportError> {
        let mut authorized = false;
        loop {
            let mut headers = self.request_headers().await;
            headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
            if let Some(token) = token.and_then(|token| HeaderValue::from_str(token).ok()) {
                headers.insert("last-event-id", token);
            }
            let reply = self.send(Method::GET, headers, None, false).await?;
            if let Some(error) = refused_elsewhere(&reply) {
                return Err(error);
            }
            let response = reply.response;
            let status = response.status();
            if status.is_success() {
                return Ok(Some(response));
            }
            if status == StatusCode::METHOD_NOT_ALLOWED {
                return Ok(None);
            }
            if status == StatusCode::UNAUTHORIZED
                && !authorized
                && let Some(auth) = &self.auth
            {
                authorized = true;
                auth.authorize(header(&response, WWW_AUTHENTICATE.as_str()))
                    .await
                    .map_err(|reason| TransportError::new(Some(status.as_u16()), reason))?;
                continue;
            }
            return Err(TransportError::new(
                Some(status.as_u16()),
                "Streamable HTTP error: Failed to open SSE stream",
            ));
        }
    }

    /// Delivers the events until the stream ends. A stream that owes a response resumes when it
    /// is the server stream or the server gave it an event id.
    async fn read_stream(
        &self,
        mut response: Response,
        reconnectable: bool,
        replay: Option<RequestId>,
    ) -> Option<Resume> {
        let mut parser = Parser::default();
        let mut events: Vec<Event> = Vec::new();
        let mut token = None;
        let mut answered = false;
        while let Ok(Some(chunk)) = response.chunk().await {
            if parser.feed(&chunk, &mut events).is_err() {
                return None;
            }
            if let Some(retry) = parser.retry {
                *lock(&self.server_retry) = Some(retry);
            }
            for event in events.drain(..) {
                if let Some(id) = event.id.filter(|id| !id.is_empty()) {
                    token = Some(id);
                }
                if event.data.is_empty() || event.event.as_deref().is_some_and(|x| x != "message") {
                    continue;
                }
                let Ok(mut message) = Message::parse(&event.data) else {
                    continue;
                };
                if let Message::Response { id, .. } = &mut message {
                    answered = true;
                    if let Some(replay) = &replay {
                        *id = replay.clone();
                    }
                }
                self.receive(message).await;
            }
        }
        ((reconnectable || token.is_some()) && !answered).then_some(Resume { token, replay })
    }

    async fn resume(&self, mut resume: Resume) {
        let mut attempt = 0;
        while attempt < MAX_RECONNECT_ATTEMPTS {
            let server = *lock(&self.server_retry);
            let delay = server.unwrap_or_else(|| {
                (FIRST_RECONNECT_DELAY_MS * RECONNECT_GROWTH.powi(attempt as i32))
                    .min(MAX_RECONNECT_DELAY_MS) as u64
            });
            tokio::time::sleep(Duration::from_millis(delay)).await;
            match self.open_stream(resume.token.as_deref()).await {
                Ok(Some(response)) => {
                    let replay = resume.replay.clone();
                    match self.read_stream(response, true, replay).await {
                        Some(next) => resume = next,
                        None => return,
                    }
                    attempt = 0;
                }
                Ok(None) => return,
                Err(_) => attempt += 1,
            }
        }
    }
}

fn undelivered(message: String) -> TransportError {
    TransportError {
        status: None,
        message,
        undelivered: true,
    }
}
