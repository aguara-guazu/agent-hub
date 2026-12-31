//! `speaker-tab-server.ts`: the page where the person shares the tab of the call, served on this
//! computer to one recording and one choice of source.

use std::convert::Infallible;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use http_body_util::channel::{Channel, Sender};
use http_body_util::{BodyExt as _, Either, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

use super::view::{MOST_AGE, MOST_BYTES, MOST_POINTS};
use crate::i18n::{Language, Texts};
use crate::{BoxFuture, Clock, lock};

const SCRIPT: &str = include_str!("speaker-tab.js");
const PATIENCE: Duration = Duration::from_secs(10);
const HEADERS: [(&str, &str); 5] = [
    ("cache-control", "no-store"),
    ("referrer-policy", "no-referrer"),
    ("x-content-type-options", "nosniff"),
    (
        "content-security-policy",
        "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; media-src 'self' blob: mediastream:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
    ),
    (
        "permissions-policy",
        "camera=(), microphone=(), display-capture=(self)",
    ),
];

/// A picture that the page sent.
pub struct Sent {
    pub at: i64,
    pub tile: bool,
    pub picture: Vec<u8>,
    /// Whether the page that sent it is still the one of this session.
    pub connected: Box<dyn Fn() -> bool + Send + Sync>,
}

/// Reads a picture. `false` when it cannot, which ends what the page does.
pub type OnPicture = Arc<dyn Fn(Sent) -> BoxFuture<'static, bool> + Send + Sync>;

type Body = Either<Full<Bytes>, Channel<Bytes>>;

/// The page that listens.
struct Page {
    lease: String,
    events: Sender<Bytes>,
    number: u64,
}

#[derive(Default)]
struct State {
    page: Option<Page>,
    pages: u64,
    processing: bool,
    talking: bool,
    last_sample: i64,
}

struct Served {
    prefix: String,
    origin: String,
    texts: Arc<Texts>,
    now: Clock,
    on_picture: OnPicture,
    state: Mutex<State>,
}

pub struct Tab {
    pub url: String,
    served: Arc<Served>,
    server: JoinHandle<()>,
}

/// 24 random bytes, which only who was told them knows.
fn key() -> io::Result<String> {
    let mut bytes = [0; 24];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn page(texts: &Texts) -> String {
    let lang = match texts.language() {
        Language::Es => "es",
        Language::En => "en",
    };
    let t = |key: &str| texts.text(key, &[]);
    format!(
        r#"<!doctype html><html lang="{lang}"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title} · Agent Hub</title><style>
:root{{color-scheme:light dark;font:16px/1.5 system-ui}}body{{margin:8vh auto;padding:0 24px;max-width:48rem}}
h1{{font-size:1.6rem}}button{{font:inherit;padding:.45em .9em;margin:0 .45em .45em 0;cursor:pointer}}
canvas{{display:block;max-width:100%;max-height:68vh;cursor:crosshair;touch-action:none}}
</style><main><h1>{title}</h1><p>{hint}</p>
<button id="start">{share}</button><button id="region" hidden>{mark}</button>
<button id="stop" hidden>{stop}</button>
<p id="status" role="status" data-sharing="{sharing}" data-stopped="{stopped}" data-ended="{ended}" data-fallback="{fallback}" data-mark="{mark_hint}" data-busy="{busy}" data-ocr="{ocr}"></p>
</main><script src="speaker-tab.js" defer></script></html>"#,
        title = t("tray.recordTab"),
        hint = t("recording.tabHint"),
        share = t("recording.tabShare"),
        mark = t("recording.markSpeaker"),
        stop = t("recording.tabStop"),
        sharing = t("recording.tabSharing"),
        stopped = t("recording.tabStopped"),
        ended = t("recording.tabEnded"),
        fallback = t("recording.tabFallback"),
        mark_hint = t("recording.markHint"),
        busy = t("recording.tabBusy"),
        ocr = t("recording.tabOcrFailed"),
    )
}

fn finish(status: u16) -> Response<Body> {
    let mut response = Response::new(Either::Left(Full::default()));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
}

fn shown(body: Body, kind: &'static str) -> Response<Body> {
    let mut response = Response::new(body);
    let kind = HeaderValue::from_static(kind);
    response.headers_mut().insert("content-type", kind);
    response
}

/// The width and the height of a PNG of `length` bytes, when it is one.
fn points(data: &[u8], length: usize) -> Option<u64> {
    let marked = data.len() == length
        && data.starts_with(b"\x89PNG\r\n\x1a\n")
        && data.get(12..16) == Some(b"IHDR");
    let side = |at: usize| {
        let bytes = data.get(at..at + 4)?.try_into().ok()?;
        Some(u64::from(u32::from_be_bytes(bytes)))
    };
    Some(side(16).filter(|_| marked)? * side(20)?)
}

impl Served {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn holds(&self, lease: &str) -> bool {
        self.state()
            .page
            .as_ref()
            .is_some_and(|page| page.lease == lease)
    }

    async fn answer(self: Arc<Self>, request: Request<Incoming>) -> Response<Body> {
        let mut response = self.route(request).await;
        for (name, value) in HEADERS {
            let name = HeaderName::from_static(name);
            let value = HeaderValue::from_static(value);
            response.headers_mut().insert(name, value);
        }
        response
    }

    async fn route(self: &Arc<Self>, request: Request<Incoming>) -> Response<Body> {
        let header = |name: &str| {
            let value = request.headers().get(name);
            value.and_then(|value| value.to_str().ok())
        };
        let path = request.uri().path_and_query();
        let path = path.map_or("", |path| path.as_str());
        let host = header("host").unwrap_or_default();
        if !path.starts_with(&self.prefix) || format!("http://{host}") != self.origin {
            return finish(404);
        }
        let origin = header("origin");
        if origin.is_some_and(|origin| !origin.is_empty() && origin != self.origin) {
            return finish(403);
        }
        let rest = &path[self.prefix.len()..];
        let (route, query) = rest.split_once('?').unwrap_or((rest, ""));
        let asks = |method: Method, name: &str| *request.method() == method && route == name;
        if asks(Method::GET, "") {
            let page = Full::new(Bytes::from(page(&self.texts)));
            return shown(Either::Left(page), "text/html;charset=utf-8");
        }
        if asks(Method::GET, "speaker-tab.js") {
            let script = Full::new(Bytes::from_static(SCRIPT.as_bytes()));
            return shown(Either::Left(script), "text/javascript");
        }
        if asks(Method::GET, "events") {
            return self.listen();
        }
        if !asks(Method::POST, "frame") {
            return finish(404);
        }
        let lease = header("x-hub-session").unwrap_or_default().to_owned();
        if origin != Some(&self.origin) || !self.holds(&lease) {
            return finish(403);
        }
        if header("content-type") != Some("image/png") {
            return finish(415);
        }
        let length = header("content-length").and_then(|length| length.parse::<usize>().ok());
        let Some(length) = length.filter(|length| (1..=MOST_BYTES).contains(length)) else {
            return finish(413);
        };
        let query: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        let param = |name: &str| {
            let found = query.iter().find(|(key, _)| key == name);
            found.map(|(_, value)| value.as_str())
        };
        let at = param("at").and_then(|at| at.parse::<i64>().ok());
        let at = at.filter(|at| (self.now)().saturating_sub(*at).saturating_abs() <= MOST_AGE);
        let tile = match param("tile") {
            Some("0") => Some(false),
            Some("1") => Some(true),
            _ => None,
        };
        let (Some(at), Some(tile)) = (at, tile) else {
            return finish(400);
        };
        {
            let mut state = self.state();
            if state.processing {
                return finish(429);
            }
            state.processing = true;
        }
        let status = self
            .receive(request.into_body(), lease, length, at, tile)
            .await;
        self.state().processing = false;
        finish(status)
    }

    async fn receive(
        self: &Arc<Self>,
        body: Incoming,
        lease: String,
        length: usize,
        at: i64,
        tile: bool,
    ) -> u16 {
        let read = tokio::time::timeout(PATIENCE, Limited::new(body, MOST_BYTES).collect()).await;
        let Ok(Ok(body)) = read else { return 503 };
        if !self.holds(&lease) {
            return 410;
        }
        let picture = body.to_bytes().to_vec();
        let readable = length >= 24 && points(&picture, length).is_some_and(|it| it <= MOST_POINTS);
        if !readable {
            return 400;
        }
        let own = self.clone();
        let sent = Sent {
            at,
            tile,
            picture,
            connected: Box::new(move || own.holds(&lease)),
        };
        // Apart, so that a failure while it reads answers like one of what reads.
        let read = tokio::spawn((self.on_picture)(sent)).await;
        if read.unwrap_or(false) { 204 } else { 503 }
    }

    /// The stream of the levels, for one page at a time.
    fn listen(self: &Arc<Self>) -> Response<Body> {
        let mut state = self.state();
        if state.page.is_some() {
            return finish(409);
        }
        let Ok(lease) = key() else {
            return finish(503);
        };
        let (mut events, body) = Channel::new(32);
        let ready = Bytes::from(format!("event: ready\ndata: {lease}\n\n"));
        if events.try_send(hyper::body::Frame::data(ready)).is_err() {
            return finish(503);
        }
        state.pages += 1;
        let number = state.pages;
        state.page = Some(Page {
            lease,
            events,
            number,
        });
        state.talking = false;
        state.last_sample = 0;
        shown(Either::Right(body), "text/event-stream")
    }

    async fn attend(self: Arc<Self>, stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        // Which page this connection listens for, to let go of it when it ends.
        let listens = Arc::new(Mutex::new(None));
        let (own, heard) = (self.clone(), listens.clone());
        let service = service_fn(move |request| {
            let (own, heard) = (own.clone(), heard.clone());
            async move {
                let response = own.clone().answer(request).await;
                if matches!(response.body(), Either::Right(_)) {
                    let number = own.state().page.as_ref().map(|page| page.number);
                    *lock(&heard) = number;
                }
                Ok::<_, Infallible>(response)
            }
        });
        let mut http = http1::Builder::new();
        http.timer(TokioTimer::new()).header_read_timeout(PATIENCE);
        // What fails here is the connection of a page that left.
        let _ = http.serve_connection(TokioIo::new(stream), service).await;
        let listened = *lock(&listens);
        if listened.is_some() {
            let mut state = self.state();
            if state.page.as_ref().map(|page| page.number) == listened {
                state.page = None;
            }
        }
    }

    async fn serve(self: Arc<Self>, listener: TcpListener) {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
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
    }
}

impl Tab {
    pub async fn open(texts: Arc<Texts>, now: Clock, on_picture: OnPicture) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
        let prefix = format!("/{}/", key()?);
        let url = format!("{origin}{prefix}");
        let served = Arc::new(Served {
            prefix,
            origin,
            texts,
            now,
            on_picture,
            state: Mutex::default(),
        });
        let server = tokio::spawn(served.clone().serve(listener));
        Ok(Self {
            url,
            served,
            server,
        })
    }

    /// Tells the page how loud the others are.
    pub fn sample(&self, level: f64) {
        let now = (self.served.now)();
        let mut state = self.served.state();
        let active = level > 0.001;
        let wait = if active { 450 } else { 5000 };
        if state.page.is_none() || (active == state.talking && now - state.last_sample < wait) {
            return;
        }
        state.talking = active;
        state.last_sample = now;
        let told = Bytes::from(format!("data: {} {now}\n\n", u8::from(active)));
        if let Some(page) = state.page.as_mut() {
            // A page that does not take them loses the ones that do not fit.
            let _ = page.events.try_send(hyper::body::Frame::data(told));
        }
    }

    pub fn close(&self) {
        {
            let mut state = self.served.state();
            state.page = None;
        }
        self.server.abort();
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.close();
    }
}
