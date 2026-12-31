//! The HTTP server of the hub, on the loopback of the computer.

mod body;
mod console;
mod memory;
mod routing;
pub mod running;

use std::convert::Infallible;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use hub_contracts::modules::ModuleId;
use hub_contracts::{ContractError, Secret};
use hub_js::JsValue;
use hub_mcp::http_server::{self, HttpRequest, HttpResponse};
use hub_memory::cancel::CancelHandle;
use hub_memory::data::{js, object};
use hub_memory::registry::RouteId;
use hub_memory::service::{Open, ROUTES};
use hub_memory::stop::update;
use hub_memory::{Body, Cancel, Request, Response, Route, Switches};
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::http::request::Parts;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, StatusCode, Version};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OnceCell;
use tokio::task::JoinSet;

use crate::hub::Hub;
use crate::routes::{self, ENDPOINTS, Endpoint, refusal};
use crate::session::same_secret;
use body::{Out, Received, receive};
use console::Console;
use memory::{Keys, MemoryTools};
use routing::{Path, Table};

type Reply = hyper::Response<Out>;

const MCP: &str = "/api/memory/mcp";
const MCP_BODY: usize = 36_000_000;
/// Longer than the clients keep a connection they do not use: they must be the ones to close it.
const IDLE: Duration = Duration::from_secs(120);
/// What an answer in course has to end when the server stops.
const FAREWELL: Duration = Duration::from_secs(2);
const METHODS: &str = "GET, POST, PATCH, PUT, DELETE, OPTIONS";

pub struct Options {
    /// Folder of the compiled console.
    pub console: Option<PathBuf>,
    /// Pages of other origins that may use the hub.
    pub origins: Vec<String>,
}

#[derive(Clone, Copy)]
enum Target {
    Hub(&'static Endpoint),
    /// Answers also while the memory cannot open.
    Service(&'static Route),
    Module(RouteId, Option<usize>),
}

impl Target {
    fn body_limit(self) -> Option<usize> {
        match self {
            Self::Hub(endpoint) => endpoint.body_limit,
            Self::Service(route) => route.body_limit,
            Self::Module(_, limit) => limit,
        }
    }
}

/// The routes of an open memory.
struct Mounted {
    open: Arc<Open>,
    table: Table<Target>,
}

pub struct Server {
    hub: Arc<Hub>,
    console: Option<Console>,
    origins: Vec<String>,
    own: Table<Target>,
    memory: OnceCell<Mounted>,
    /// Of the gateway, for the tools of the memory.
    credential: Secret,
    stop: Cancel,
}

fn json(status: u16, value: &JsValue) -> Reply {
    let mut reply = Reply::new(hub_js::stringify(value).into());
    *reply.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let kind = HeaderValue::from_static("application/json; charset=utf-8");
    reply.headers_mut().insert(header::CONTENT_TYPE, kind);
    reply
}

fn refused(error: &ContractError) -> Reply {
    let mut reply = json(error.status, &refusal(error));
    if error.code.as_deref() == Some("restore_diagnostics_busy") {
        let soon = HeaderValue::from_static("1");
        reply.headers_mut().insert(header::RETRY_AFTER, soon);
    }
    reply
}

/// The gateway asks again on its own.
fn draining() -> Reply {
    let message = "Agent Hub se está actualizando; reintente en unos segundos";
    let mut reply = json(503, &object([("detail", js(message))]));
    let headers = reply.headers_mut();
    let yes = HeaderValue::from_static("1");
    headers.insert(HeaderName::from_static("x-agenthub-draining"), yes);
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
    reply
}

fn unknown() -> Reply {
    refused(&ContractError::new(404, "ruta inexistente"))
}

async fn sent(response: Response) -> Reply {
    let mut reply = match response.body {
        Body::Json(value) => json(response.status, &value),
        Body::Empty => Reply::new(Out::empty()),
        Body::Bytes(content) => Reply::new(content.into()),
        Body::File(path) => match Out::file(&path).await {
            Ok(file) => Reply::new(file),
            Err(_) => return refused(&ContractError::internal()),
        },
    };
    if let Ok(status) = StatusCode::from_u16(response.status) {
        *reply.status_mut() = status;
    }
    for (name, value) in response.headers {
        let name = HeaderName::from_bytes(name.as_bytes());
        let value = HeaderValue::from_bytes(value.as_bytes());
        if let (Ok(name), Ok(value)) = (name, value) {
            reply.headers_mut().insert(name, value);
        }
    }
    reply
}

/// Lowercase names; what came more than once is joined.
fn headers(from: &HeaderMap) -> Vec<(String, String)> {
    let names = from.keys().map(|name| {
        let values = from.get_all(name).iter();
        let values = values.map(|value| String::from_utf8_lossy(value.as_bytes()));
        (
            name.as_str().to_owned(),
            values.collect::<Vec<_>>().join(", "),
        )
    });
    names.collect()
}

fn text(headers: &HeaderMap, name: impl header::AsHeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

/// Tells the work of a request that whoever asked for it left.
struct Present(Option<CancelHandle>);

impl Drop for Present {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.cancel();
        }
    }
}

impl Server {
    /// `stop` ends the waits of the requests in course.
    pub fn new(hub: Arc<Hub>, options: Options, stop: Cancel) -> Result<Self, String> {
        let console = match &options.console {
            Some(folder) => {
                let console = Console::new(folder);
                Some(console.map_err(|error| format!("{}: {error}", folder.display()))?)
            }
            None => None,
        };
        let endpoints = ENDPOINTS.into_iter().flatten();
        let endpoints = endpoints.map(|one| (one.method, one.path, Target::Hub(one)));
        let service = ROUTES.iter().chain(update::ROUTES);
        let service = service.map(|one| (one.method, one.path, Target::Service(one)));
        let credential = hub.memory.credential().map_err(|error| error.to_string())?;
        Ok(Self {
            console,
            origins: options.origins,
            own: Table::new(endpoints.chain(service)),
            memory: OnceCell::new(),
            credential: Secret::new(credential.token.expose()),
            hub,
            stop,
        })
    }

    async fn mounted(&self) -> Result<&Mounted, ContractError> {
        let mount = || async {
            let open = self.hub.memory.open().await?;
            let routes = open.registry.routes().map(|(id, route)| {
                let target = Target::Module(id, route.body_limit);
                (route.method, route.path, target)
            });
            let table = Table::new(routes);
            Ok(Mounted { open, table })
        };
        self.memory.get_or_try_init(mount).await
    }

    /// The headers for a page of another origin, and the answer to what its browser asks first.
    fn shared(&self, method: &Method, asked: &HeaderMap) -> (HeaderMap, Option<Reply>) {
        let mut shared = HeaderMap::new();
        let origin = asked.get(header::ORIGIN);
        let known = |origin: &HeaderValue| self.origins.iter().any(|known| origin == known);
        if let Some(origin) = origin.filter(|origin| known(origin)) {
            shared.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        }
        let mut vary = "Origin";
        let yes = HeaderValue::from_static("true");
        shared.insert(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, yes);
        let mut first = None;
        if method == Method::OPTIONS {
            if origin.is_none() || !asked.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD) {
                let mut reply = Reply::new("Invalid Preflight Request".to_owned().into());
                *reply.status_mut() = StatusCode::BAD_REQUEST;
                let kind = HeaderValue::from_static("text/plain");
                reply.headers_mut().insert(header::CONTENT_TYPE, kind);
                first = Some(reply);
            } else {
                vary = "Origin, Access-Control-Request-Headers";
                let methods = HeaderValue::from_static(METHODS);
                shared.insert(header::ACCESS_CONTROL_ALLOW_METHODS, methods);
                if let Some(names) = asked.get(header::ACCESS_CONTROL_REQUEST_HEADERS) {
                    shared.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, names.clone());
                }
                let mut reply = Reply::new(Out::empty());
                *reply.status_mut() = StatusCode::NO_CONTENT;
                first = Some(reply);
            }
        }
        shared.insert(header::VARY, HeaderValue::from_static(vary));
        (shared, first)
    }

    async fn answer(self: Arc<Self>, request: hyper::Request<Incoming>) -> Reply {
        let (head, mut incoming) = request.into_parts();
        if head.version == Version::HTTP_11 && !head.headers.contains_key(header::HOST) {
            let mut reply = Reply::new(Out::empty());
            *reply.status_mut() = StatusCode::BAD_REQUEST;
            let close = HeaderValue::from_static("close");
            reply.headers_mut().insert(header::CONNECTION, close);
            return reply;
        }
        let (shared, first) = self.shared(&head.method, &head.headers);
        let mut reply = match first {
            Some(reply) => reply,
            None => match self.route(&head, &mut incoming).await {
                Ok(reply) => reply,
                Err(error) => refused(&error),
            },
        };
        body::discard(&mut incoming).await;
        reply.headers_mut().extend(shared);
        reply
    }

    async fn route(
        self: &Arc<Self>,
        head: &Parts,
        incoming: &mut Incoming,
    ) -> Result<Reply, ContractError> {
        let (address, method) = (head.uri.path(), &head.method);
        let path = Path::parse(address)?;
        if path.is(MCP) {
            let Some(call) = self.hub.memory.drain().admit() else {
                return Ok(draining());
            };
            let reply = self.tools(method, &head.headers, incoming).await;
            let reply = reply.unwrap_or_else(|error| refused(&error));
            return Ok(reply.map(|content| Out::Counted {
                content: Box::new(content),
                _call: call,
            }));
        }
        let wanted = match *method {
            Method::HEAD => "GET",
            _ => method.as_str(),
        };
        let mut found = self.own.find(wanted, &path);
        if found.is_none() && address.starts_with("/api/") {
            found = self.mounted().await?.table.find(wanted, &path);
        }
        let Some((target, params)) = found else {
            let page = !address.starts_with("/api/") && wanted == "GET";
            let page = match self.console.as_ref().filter(|_| page) {
                Some(console) => console.answer(&path, &head.headers).await,
                None => None,
            };
            return Ok(page.unwrap_or_else(unknown));
        };
        let received = match *method {
            Method::POST | Method::PUT | Method::PATCH | Method::DELETE => {
                let archives = matches!(target, Target::Hub(one) if one.takes_archives());
                receive(&head.headers, incoming, target.body_limit(), archives).await?
            }
            _ => Received::default(),
        };
        let (present, cancel) = Cancel::pair();
        let request = Request {
            params,
            query: routing::query(head.uri.query().unwrap_or_default()),
            headers: headers(&head.headers),
            body: received.body,
            actor: None,
            cancel,
        };
        let server = self.clone();
        let work = async move { server.run(target, request, received.archive).await };
        self.finish(present, work).await
    }

    /// Runs `work` to its end, also when whoever asked for it leaves: it only learns so.
    async fn finish(
        &self,
        present: CancelHandle,
        work: impl Future<Output = Result<Reply, ContractError>> + Send + 'static,
    ) -> Result<Reply, ContractError> {
        let mut present = Present(Some(present));
        let mut work = tokio::spawn(work);
        let done = tokio::select! {
            done = &mut work => done,
            () = self.stop.cancelled() => {
                drop(present.0.take().inspect(CancelHandle::cancel));
                work.await
            }
        };
        present.0 = None;
        done.map_err(|_| ContractError::internal())?
    }

    async fn run(
        &self,
        target: Target,
        request: Request,
        archive: Vec<u8>,
    ) -> Result<Reply, ContractError> {
        let doors = Keys(self.hub.clone());
        let response = match target {
            Target::Hub(endpoint) => {
                let hub = self.hub.clone();
                routes::answer(hub, endpoint, request, archive).await?
            }
            Target::Service(route) => self.hub.memory.handle(route, request, &doors).await?,
            Target::Module(id, _) => {
                let registry = &self.mounted().await?.open.registry;
                registry.handle(id, request, &doors).await?
            }
        };
        Ok(sent(response).await)
    }

    /// The MCP server of the memory, without sessions. Only the gateway has its credential.
    async fn tools(
        &self,
        method: &Method,
        headers: &HeaderMap,
        incoming: &mut Incoming,
    ) -> Result<Reply, ContractError> {
        let given = text(headers, header::AUTHORIZATION).unwrap_or_default();
        if !same_secret(given, self.credential.expose()) {
            return Err(ContractError::new(401, "Credencial de memoria inválida"));
        }
        if !self.hub.store.enabled(ModuleId::Mcp) {
            let off = object([
                ("code", js("module_disabled")),
                ("module", js(ModuleId::Mcp.as_str())),
                ("detail", js("MCP está desactivado en Ajustes")),
            ]);
            return Ok(json(409, &off));
        }
        let received = receive(headers, incoming, Some(MCP_BODY), false).await?;
        let open = self.mounted().await?.open.clone();
        let ready = open.store.read(|sql| Ok(sql.query("SELECT 1", &[])?));
        ready.await?;
        let owned = |name: &str| text(headers, name).map(str::to_owned);
        let method = method.as_str().to_owned();
        let accept = owned("accept");
        let content_type = owned("content-type");
        let protocol_version = owned("mcp-protocol-version");
        let (present, cancel) = Cancel::pair();
        let work = async move {
            let tools = Arc::new(MemoryTools { open, cancel });
            let request = HttpRequest {
                method: &method,
                accept: accept.as_deref(),
                content_type: content_type.as_deref(),
                protocol_version: protocol_version.as_deref(),
                body: received.body,
            };
            let answer = http_server::handle(memory::info(), tools, request).await;
            let (status, headers, body) = match answer {
                HttpResponse::Complete {
                    status,
                    headers,
                    body,
                } => (status, headers, body.map_or(Out::empty(), Out::from)),
                HttpResponse::EventStream { headers } => (200, headers, Out::Held),
            };
            let mut reply = Reply::new(body);
            if let Ok(status) = StatusCode::from_u16(status) {
                *reply.status_mut() = status;
            }
            for (name, value) in headers {
                let value = HeaderValue::from_static(value);
                reply.headers_mut().insert(name, value);
            }
            Ok(reply)
        };
        self.finish(present, work).await
    }

    async fn attend(self: Arc<Self>, stream: TcpStream) {
        // An answer in two parts would wait for the acknowledgement of the first one.
        let _ = stream.set_nodelay(true);
        let stop = self.stop.clone();
        let service = service_fn(move |request| {
            let server = self.clone();
            async move { Ok::<_, Infallible>(server.answer(request).await) }
        });
        let mut http = http1::Builder::new();
        http.timer(TokioTimer::new()).header_read_timeout(IDLE);
        let mut connection = pin!(http.serve_connection(TokioIo::new(stream), service));
        // What fails here is the connection of someone who left.
        tokio::select! {
            _ = connection.as_mut() => {}
            () = stop.cancelled() => {
                connection.as_mut().graceful_shutdown();
                let _ = connection.await;
            }
        }
    }

    /// Attends until the stop, and then what is in course for a moment.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                () = self.stop.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        connections.spawn(self.clone().attend(stream));
                    }
                    // Without descriptors left it would fail again at once.
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                },
                Some(_) = connections.join_next() => {}
            }
        }
        drop(listener);
        let ended = async { while connections.join_next().await.is_some() {} };
        let _ = tokio::time::timeout(FAREWELL, ended).await;
    }
}
