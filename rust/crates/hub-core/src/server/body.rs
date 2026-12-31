//! What comes in and what goes out.

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use http_body_util::{BodyExt, Limited};
use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::stop::drain::InFlight;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, TRANSFER_ENCODING};
use tokio::fs::File;
use tokio::io::{AsyncRead, ReadBuf};

/// Bytes of the body of a route that declares no limit of its own.
const LIMIT: usize = 1024 * 1024;
const CHUNK: usize = 64 * 1024;
/// For what nobody is going to read.
const LEFTOVER: Duration = Duration::from_secs(2);
const ARCHIVES: [&str; 3] = [
    "application/zip",
    "application/x-zip-compressed",
    "application/octet-stream",
];

#[derive(Default)]
pub struct Received {
    pub body: Option<JsValue>,
    /// The content of an archive.
    pub archive: Vec<u8>,
}

fn refused<T>(status: u16, message: &str) -> Result<T, ContractError> {
    Err(ContractError::new(status, message))
}

/// `type/subtype` in lowercase.
fn media_type(headers: &HeaderMap) -> Option<Option<String>> {
    let header = headers.get(CONTENT_TYPE)?;
    let essence = header.to_str().ok().and_then(|text| {
        let essence = text.split(';').next().unwrap_or_default().trim();
        let (kind, subtype) = essence.split_once('/')?;
        let token = |part: &str| {
            let plain = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+.^`|~_-".contains(c);
            !part.is_empty() && part.chars().all(plain)
        };
        (token(kind) && token(subtype)).then(|| essence.to_ascii_lowercase())
    });
    Some(essence)
}

/// Reads what is left of a request that was answered before its end. Closing a connection with
/// something unread resets it, and whoever is still sending would lose the answer.
pub async fn discard(incoming: &mut Incoming) {
    let rest = async { while let Some(Ok(_)) = incoming.frame().await {} };
    let _ = tokio::time::timeout(LEFTOVER, rest).await;
}

/// Reads the body of a request whose method takes one. `archives` when the route takes them.
pub async fn receive(
    headers: &HeaderMap,
    incoming: &mut Incoming,
    limit: Option<usize>,
    archives: bool,
) -> Result<Received, ContractError> {
    let announced = headers.get(CONTENT_LENGTH);
    let announced = announced.and_then(|length| length.to_str().ok()?.parse::<usize>().ok());
    let kind = match media_type(headers) {
        Some(Some(kind)) => kind,
        None if announced.unwrap_or(0) == 0 && !headers.contains_key(TRANSFER_ENCODING) => {
            return Ok(Received::default());
        }
        _ => return refused(415, "Unsupported Media Type"),
    };
    let archive = archives && ARCHIVES.contains(&kind.as_str());
    if !archive && kind != "application/json" && kind != "text/plain" {
        return refused(415, "Unsupported Media Type");
    }
    let limit = limit.unwrap_or(LIMIT);
    let large = || refused(413, "Request body is too large");
    if announced.is_some_and(|length| length > limit) {
        return large();
    }
    let content = match Limited::new(incoming, limit).collect().await {
        Ok(content) => content.to_bytes(),
        Err(error) if error.is::<http_body_util::LengthLimitError>() => return large(),
        Err(_) => return refused(400, "Request body size did not match Content-Length"),
    };
    if archive {
        return Ok(Received {
            body: None,
            archive: content.into(),
        });
    }
    let text = String::from_utf8_lossy(&content);
    let body = match kind.as_str() {
        "text/plain" => JsValue::String(text.as_ref().into()),
        _ if content.is_empty() => {
            let message = "Body cannot be empty when content-type is set to 'application/json'";
            return refused(400, message);
        }
        _ => match hub_js::parse(text.strip_prefix('\u{feff}').unwrap_or(&text)) {
            Ok(body) => body,
            Err(hub_js::Error::Depth) => {
                let message = "El contenido tiene demasiados niveles";
                return Err(ContractError::coded(400, message, "json_too_deep"));
            }
            Err(_) => {
                let message = "Body is not valid JSON but content-type is set to \
                               'application/json'";
                return refused(400, message);
            }
        },
    };
    Ok(Received {
        body: Some(body),
        archive: Vec::new(),
    })
}

/// The content of an answer.
pub enum Out {
    Whole(Bytes),
    /// Read as it is sent, to the length it had when it was opened.
    File {
        file: File,
        left: u64,
    },
    /// Open and silent until the client leaves.
    Held,
    /// Counts as in course until its end, or until the client leaves.
    Counted {
        content: Box<Out>,
        _call: InFlight,
    },
}

impl Out {
    pub fn empty() -> Self {
        Self::Whole(Bytes::new())
    }

    pub async fn file(path: &Path) -> io::Result<Self> {
        let file = File::open(path).await?;
        let left = file.metadata().await?.len();
        Ok(Self::File { file, left })
    }
}

impl From<String> for Out {
    fn from(text: String) -> Self {
        Self::Whole(text.into())
    }
}

impl From<Vec<u8>> for Out {
    fn from(content: Vec<u8>) -> Self {
        Self::Whole(content.into())
    }
}

impl Body for Out {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        match self.get_mut() {
            Self::Whole(content) if content.is_empty() => Poll::Ready(None),
            Self::Whole(content) => Poll::Ready(Some(Ok(Frame::data(std::mem::take(content))))),
            Self::File { left: 0, .. } => Poll::Ready(None),
            Self::File { file, left } => {
                let size = usize::try_from(*left).unwrap_or(CHUNK).min(CHUNK);
                let mut chunk = vec![0; size];
                let mut buffer = ReadBuf::new(&mut chunk);
                ready!(Pin::new(file).poll_read(context, &mut buffer))?;
                let read = buffer.filled().len();
                if read == 0 {
                    return Poll::Ready(Some(Err(io::ErrorKind::UnexpectedEof.into())));
                }
                chunk.truncate(read);
                *left -= read as u64;
                Poll::Ready(Some(Ok(Frame::data(chunk.into()))))
            }
            Self::Held => Poll::Pending,
            Self::Counted { content, .. } => Pin::new(content.as_mut()).poll_frame(context),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Whole(content) => content.is_empty(),
            Self::File { left, .. } => *left == 0,
            Self::Held => false,
            Self::Counted { content, .. } => content.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Whole(content) => SizeHint::with_exact(content.len() as u64),
            Self::File { left, .. } => SizeHint::with_exact(*left),
            Self::Held => SizeHint::default(),
            Self::Counted { content, .. } => content.size_hint(),
        }
    }
}
