//! What a transport delivers to a peer besides messages.

use std::fmt;

use crate::jsonrpc::{Message, RequestId};
use tokio::sync::mpsc;

/// A request that never got a response because its exchange failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    /// HTTP status of the refusal, when there was a response.
    pub status: Option<u16>,
    pub message: String,
    /// `true` only when the request certainly never reached the local core.
    pub undelivered: bool,
}

impl TransportError {
    pub fn new(status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            undelivered: false,
        }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {}

#[derive(Debug)]
pub enum Incoming {
    Message(Message),
    Failed {
        id: RequestId,
        error: TransportError,
    },
}

/// The two directions of a connected transport. Closing `incoming` ends the peer; the transport
/// stops writing when `outgoing` has no senders left.
pub struct Channels {
    pub outgoing: mpsc::Sender<Message>,
    pub incoming: mpsc::Receiver<Incoming>,
}
