//! Request and response lifecycle over a pair of message channels, as `shared/protocol.js`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_js::{JsString, JsValue};
use tokio::sync::{mpsc, oneshot, watch};

use crate::jsonrpc::{Message, RequestId, RpcError};
use crate::protocol::error_code;
use crate::transport::{Channels, Incoming, TransportError};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_millis(60_000);
/// Messages a transport may queue in each direction before the producer waits.
pub const CHANNEL_CAPACITY: usize = 64;

pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<JsValue, RpcError>> + Send>>;

/// The other side's requests and notifications. `ping` and cancellation never reach it.
pub trait Handler: Send + Sync + 'static {
    fn request(&self, method: &str, params: Option<JsValue>) -> Option<HandlerFuture> {
        let _ = (method, params);
        None
    }

    fn notification(&self, method: &str, params: Option<JsValue>) {
        let _ = (method, params);
    }
}

impl Handler for () {}

/// Why a request has no result.
#[derive(Debug, PartialEq)]
pub enum RequestError {
    /// The server answered an error, the request timed out or the connection closed.
    Rpc(RpcError),
    Transport(TransportError),
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(error) => error.fmt(formatter),
            Self::Transport(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for RequestError {}

impl From<RpcError> for RequestError {
    fn from(error: RpcError) -> Self {
        Self::Rpc(error)
    }
}

type Reply = Result<JsValue, RequestError>;
type Pending = Option<HashMap<i64, oneshot::Sender<Reply>>>;

struct State {
    /// `None` once the connection is closed.
    pending: Mutex<Pending>,
    /// Incoming requests being handled; a cancelled one is removed and gets no response.
    active: Mutex<HashSet<String>>,
    next_id: AtomicI64,
    outgoing: Mutex<Option<mpsc::Sender<Message>>>,
    closed: watch::Sender<bool>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn request_key(id: &RequestId) -> String {
    match id {
        RequestId::Number(number) => format!("n{}", hub_js::format_number(*number)),
        RequestId::String(text) => format!("s{:?}", text.units()),
    }
}

pub(crate) fn object<const N: usize>(entries: [(&str, JsValue); N]) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (JsString::from(key), value))
            .collect(),
    )
}

fn closed_error() -> RpcError {
    RpcError::new(error_code::CONNECTION_CLOSED, "Connection closed")
}

impl State {
    fn sender(&self) -> Option<mpsc::Sender<Message>> {
        lock(&self.outgoing).clone()
    }

    async fn send(&self, message: Message) -> Result<(), RpcError> {
        let sender = self.sender().ok_or_else(closed_error)?;
        sender.send(message).await.map_err(|_| closed_error())
    }

    fn close(&self) {
        lock(&self.outgoing).take();
        if let Some(pending) = lock(&self.pending).take() {
            for reply in pending.into_values() {
                let _ = reply.send(Err(closed_error().into()));
            }
        }
        lock(&self.active).clear();
        self.closed.send_replace(true);
    }
}

/// One side of an MCP session. Cloning shares the connection.
#[derive(Clone)]
pub struct Peer(Arc<State>);

impl Peer {
    /// Must be called inside a tokio runtime.
    pub fn start(channels: Channels, handler: Arc<dyn Handler>) -> Self {
        let Channels {
            outgoing,
            mut incoming,
        } = channels;
        let state = Arc::new(State {
            pending: Mutex::new(Some(HashMap::new())),
            active: Mutex::default(),
            next_id: AtomicI64::new(0),
            outgoing: Mutex::new(Some(outgoing)),
            closed: watch::Sender::new(false),
        });
        let reader = Arc::clone(&state);
        let mut closed = state.closed.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    received = incoming.recv() => match received {
                        Some(Incoming::Message(message)) => {
                            receive(&reader, handler.as_ref(), message);
                        }
                        // A negative id marks a failure of the connection itself.
                        Some(Incoming::Failed { id: RequestId::Number(id), .. }) if id < 0.0 => {
                            break;
                        }
                        Some(Incoming::Failed { id, error }) => {
                            resolve(&reader, &id, Err(RequestError::Transport(error)));
                        }
                        None => break,
                    },
                    _ = closed.wait_for(|closed| *closed) => break,
                }
            }
            reader.close();
        });
        Self(state)
    }

    /// Sends a request and waits for its result. A timeout cancels it on the other side.
    pub async fn request(
        &self,
        method: &str,
        params: Option<JsValue>,
        timeout: Duration,
    ) -> Result<JsValue, RequestError> {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = oneshot::channel();
        lock(&self.0.pending)
            .as_mut()
            .ok_or_else(closed_error)?
            .insert(id, reply);
        let exchange = async {
            self.0
                .send(Message::Request {
                    id: RequestId::Number(id as f64),
                    method: method.to_owned(),
                    params,
                })
                .await?;
            response
                .await
                .map_err(|_| RequestError::from(closed_error()))?
        };
        match tokio::time::timeout(timeout, exchange).await {
            Ok(result) => result,
            Err(_) => {
                if let Some(pending) = lock(&self.0.pending).as_mut() {
                    pending.remove(&id);
                }
                let error = RpcError::new(error_code::REQUEST_TIMEOUT, "Request timed out");
                let params = object([
                    ("requestId", JsValue::Number(id as f64)),
                    (
                        "reason",
                        JsValue::String(format!("McpError: {error}").as_str().into()),
                    ),
                ]);
                let _ = self.notify("notifications/cancelled", Some(params)).await;
                Err(error.into())
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Option<JsValue>) -> Result<(), RpcError> {
        self.0
            .send(Message::Notification {
                method: method.to_owned(),
                params,
            })
            .await
    }

    /// Fails every pending request and releases the transport.
    pub fn close(&self) {
        self.0.close();
    }

    pub fn is_closed(&self) -> bool {
        *self.0.closed.borrow()
    }

    pub async fn closed(&self) {
        let mut closed = self.0.closed.subscribe();
        let _ = closed.wait_for(|closed| *closed).await;
    }
}

/// Never blocks: a handler or a full channel must not stop the responses behind it.
fn receive(state: &Arc<State>, handler: &dyn Handler, message: Message) {
    match message {
        Message::Response { id, result } => resolve(state, &id, Ok(result)),
        Message::Error { id, error } => {
            if let Some(id) = id {
                resolve(state, &id, Err(error.into()));
            }
        }
        Message::Notification { method, params } => {
            if method == "notifications/cancelled" {
                let id = params
                    .as_ref()
                    .and_then(|params| params.get("requestId"))
                    .and_then(|id| match id {
                        JsValue::Number(number) => Some(RequestId::Number(*number)),
                        JsValue::String(text) => Some(RequestId::String(text.clone())),
                        _ => None,
                    });
                if let Some(id) = id {
                    lock(&state.active).remove(&request_key(&id));
                }
            } else {
                handler.notification(&method, params);
            }
        }
        Message::Request { id, method, params } => {
            // A handler may refuse a ping; unanswered ones get the empty result.
            let work: Option<HandlerFuture> = handler.request(&method, params).or_else(|| {
                (method == "ping").then(|| -> HandlerFuture { Box::pin(async { Ok(object([])) }) })
            });
            let key = request_key(&id);
            lock(&state.active).insert(key.clone());
            let state = Arc::clone(state);
            tokio::spawn(async move {
                let outcome = match work {
                    Some(work) => work.await,
                    None => Err(RpcError::new(
                        error_code::METHOD_NOT_FOUND,
                        "Method not found",
                    )),
                };
                if !lock(&state.active).remove(&key) {
                    return;
                }
                let reply = match outcome {
                    Ok(result) => Message::Response { id, result },
                    Err(error) => Message::Error {
                        id: Some(id),
                        error,
                    },
                };
                let _ = state.send(reply).await;
            });
        }
    }
}

/// Response ids are matched as `Number(id)`.
fn resolve(state: &State, id: &RequestId, outcome: Reply) {
    let number = match id {
        RequestId::Number(number) => Some(*number),
        RequestId::String(text) => text.to_string_lossy().trim().parse::<f64>().ok(),
    };
    let Some(number) = number else { return };
    let reply = lock(&state.pending)
        .as_mut()
        .and_then(|pending| pending.remove(&(number as i64)));
    if let Some(reply) = reply {
        let _ = reply.send(outcome);
    }
}
