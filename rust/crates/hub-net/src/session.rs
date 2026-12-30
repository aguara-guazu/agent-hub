use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::JsValue;
use libudx::UdxStreamHandle;
use peeroxide::{PeerTopics, SwarmConnection};
use peeroxide_dht::secret_stream::SecretStreamWriteHalf;
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::wire::Block;
use crate::{
    DecodedFrame, FrameDecoder, Identity, MAX_PENDING_FRAMES, MAX_QUEUED_BYTES, NetError,
    NetFuture, POSITIONS_V1, SyncPeer, encode_frame, hello_now, verify_hello,
};

const WRITE_CHUNK: usize = 1_048_576;
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Projects a `hello` may list.
const HELLO_PROJECTS: usize = 1_000;

/// Asked before every chunk of a queued frame; `false` or an error drops the frame.
pub type SendGate = Arc<dyn Fn() -> NetFuture<'static, bool> + Send + Sync>;

struct Outbound {
    bytes: Vec<u8>,
    gate: Option<SendGate>,
    completed: oneshot::Sender<Result<(), NetError>>,
}

trait FrameSink: Send {
    fn write<'a>(&'a mut self, chunk: &'a [u8]) -> NetFuture<'a, ()>;
    fn destroy(&self);
}

struct StreamSink<W: AsyncWrite + Unpin + Send> {
    writer: SecretStreamWriteHalf<W>,
    stream: UdxStreamHandle,
}

impl<W: AsyncWrite + Unpin + Send> FrameSink for StreamSink<W> {
    fn write<'a>(&'a mut self, chunk: &'a [u8]) -> NetFuture<'a, ()> {
        Box::pin(async move { self.writer.write(chunk).await.map_err(stream_error) })
    }

    fn destroy(&self) {
        self.stream.destroy();
    }
}

async fn write_frames<W: FrameSink>(mut outgoing: mpsc::Receiver<Outbound>, mut sink: W) {
    while let Some(outbound) = outgoing.recv().await {
        let mut result = Ok(());
        let mut broken = false;
        for (index, chunk) in outbound.bytes.chunks(WRITE_CHUNK).enumerate() {
            if let Some(gate) = &outbound.gate
                && !gate().await.unwrap_or(false)
            {
                result = Err(NetError::new(
                    403,
                    "member_removed",
                    "El peer ya no pertenece al canal",
                ));
                // A partial line cannot be withdrawn without ending the connection.
                broken = index > 0;
                break;
            }
            if let Err(error) = sink.write(chunk).await {
                result = Err(error);
                broken = true;
                break;
            }
        }
        let _ = outbound.completed.send(result);
        if broken {
            sink.destroy();
            return;
        }
    }
}

/// Frames decoded and not yet released by the consumer.
#[derive(Default)]
struct Pending {
    frames: AtomicUsize,
    bytes: AtomicUsize,
    /// Set when the peer crossed a bound; queued frames are then discarded.
    overflowed: AtomicBool,
}

impl Pending {
    fn decode(&self, decoder: &mut FrameDecoder, block: &[u8]) -> Result<Block, NetError> {
        let frames = MAX_PENDING_FRAMES.saturating_sub(self.frames.load(Ordering::Acquire));
        let bytes = MAX_QUEUED_BYTES.saturating_sub(self.bytes.load(Ordering::Acquire));
        let decoded = decoder.push_within(block, frames, bytes);
        if decoded
            .as_ref()
            .is_err_and(|error| error.code == "frame_queue_full")
        {
            self.overflowed.store(true, Ordering::Release);
        }
        decoded
    }

    fn add(&self, bytes: usize) {
        self.frames.fetch_add(1, Ordering::AcqRel);
        self.bytes.fetch_add(bytes, Ordering::AcqRel);
    }
}

pub struct ReceivedFrame {
    frame: DecodedFrame,
    pending: Arc<Pending>,
}

impl std::ops::Deref for ReceivedFrame {
    type Target = DecodedFrame;

    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

impl Drop for ReceivedFrame {
    fn drop(&mut self) {
        self.pending.frames.fetch_sub(1, Ordering::AcqRel);
        self.pending
            .bytes
            .fetch_sub(self.frame.bytes, Ordering::AcqRel);
    }
}

fn require_join_topic(topics: &[[u8; 32]], rendezvous_topic: &[u8; 32]) -> Result<(), NetError> {
    if topics.contains(rendezvous_topic) {
        Ok(())
    } else {
        Err(NetError::new(
            403,
            "join_topic_mismatch",
            "El peer no fue encontrado por el tema de este canal",
        ))
    }
}

fn frame_type(value: &JsValue) -> Option<String> {
    value
        .get("type")
        .and_then(JsValue::as_str_units)
        .and_then(|text| text.to_utf8())
}

fn generic_send_allowed(value: &JsValue) -> Result<(), NetError> {
    if frame_type(value).as_deref() == Some("ih_join") {
        Err(NetError::new(
            403,
            "join_requires_topic",
            "ih_join requiere el topic de descubrimiento autenticado",
        ))
    } else {
        Ok(())
    }
}

/// The sending half of a session, for whoever does not read it.
#[derive(Clone)]
pub struct PeerSender {
    topics: PeerTopics,
    outbound: mpsc::Sender<Outbound>,
    stream: UdxStreamHandle,
}

pub struct PeerSession {
    pub identity: InterhubPeerIdentity,
    pub projects: Vec<String>,
    /// Both hubs announced `POSITIONS_V1`.
    pub positions: bool,
    pub local_noise: String,
    pub remote_noise: String,
    sender: PeerSender,
    topic_updates: tokio::sync::watch::Receiver<u64>,
    inbound: mpsc::Receiver<Result<DecodedFrame, NetError>>,
    pending: Arc<Pending>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
}

impl std::ops::Deref for PeerSession {
    type Target = PeerSender;

    fn deref(&self) -> &Self::Target {
        &self.sender
    }
}

impl PeerSender {
    pub async fn send(&self, value: &JsValue) -> Result<(), NetError> {
        generic_send_allowed(value)?;
        self.send_unchecked(value, None).await
    }

    /// Sends a frame carrying channel data; `gate` is asked when the frame leaves the queue.
    pub async fn send_gated(&self, value: &JsValue, gate: SendGate) -> Result<(), NetError> {
        generic_send_allowed(value)?;
        self.send_unchecked(value, Some(gate)).await
    }

    async fn send_unchecked(
        &self,
        value: &JsValue,
        gate: Option<SendGate>,
    ) -> Result<(), NetError> {
        let bytes = encode_frame(value)?;
        let (completed, result) = oneshot::channel();
        self.outbound
            .send(Outbound {
                bytes,
                gate,
                completed,
            })
            .await
            .map_err(|_| NetError::new(503, "peer_disconnected", "El peer se desconectó"))?;
        result
            .await
            .map_err(|_| NetError::new(503, "peer_disconnected", "El peer se desconectó"))?
    }

    pub fn topics(&self) -> Vec<[u8; 32]> {
        self.topics.snapshot()
    }

    pub async fn send_join(
        &self,
        rendezvous_topic: &[u8; 32],
        value: &JsValue,
    ) -> Result<(), NetError> {
        require_join_topic(&self.topics.snapshot(), rendezvous_topic)?;
        let frame_type = frame_type(value);
        if frame_type.as_deref() != Some("ih_join") {
            return Err(NetError::invalid(
                "join_frame_invalid",
                "Se esperaba un pedido ih_join",
            ));
        }
        self.send_unchecked(value, None).await
    }

    pub fn closed(&self) -> bool {
        self.stream.is_closed()
    }

    /// Ends the connection; the session then reads its end.
    pub fn destroy(&self) {
        self.stream.destroy();
    }
}

impl PeerSession {
    pub fn sender(&self) -> PeerSender {
        self.sender.clone()
    }

    /// This connection as the sync engine sees it.
    pub fn sync_peer(&self) -> SyncPeer {
        SyncPeer {
            identity: self.identity.clone(),
            positions: self.positions,
        }
    }

    pub async fn topics_changed(&mut self) -> Result<Vec<[u8; 32]>, NetError> {
        self.topic_updates.changed().await.map_err(|_| {
            NetError::new(
                503,
                "peer_disconnected",
                "El seguimiento de topics se cerró",
            )
        })?;
        Ok(self.topics.snapshot())
    }

    pub async fn next_frame(&mut self) -> Result<Option<ReceivedFrame>, NetError> {
        loop {
            return match self.inbound.recv().await {
                Some(Ok(frame)) => {
                    let frame = ReceivedFrame {
                        frame,
                        pending: Arc::clone(&self.pending),
                    };
                    if self.pending.overflowed.load(Ordering::Acquire) {
                        continue;
                    }
                    Ok(Some(frame))
                }
                Some(Err(error)) => {
                    // An invalid line closes here, once the frames before it were handed out.
                    self.sender.destroy();
                    Err(error)
                }
                None => Ok(None),
            };
        }
    }

    pub async fn close(mut self) {
        self.sender.destroy();
        if let Some(task) = self.reader.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.writer.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for PeerSession {
    fn drop(&mut self) {
        self.sender.destroy();
        if let Some(task) = &self.reader {
            task.abort();
        }
        if let Some(task) = &self.writer {
            task.abort();
        }
    }
}

/// The transport names its failures in English, and the message reaches the network status.
fn stream_error<E>(_: E) -> NetError {
    NetError::new(503, "peer_disconnected", "El peer se desconectó")
}

/// Hands a decoded block to the consumer without ever waiting for it: the bounds in `Pending`
/// keep the channel from filling. `false` when the consumer is gone.
fn deliver(
    sender: &mpsc::Sender<Result<DecodedFrame, NetError>>,
    pending: &Pending,
    frames: Vec<DecodedFrame>,
) -> bool {
    for frame in frames {
        pending.add(frame.bytes);
        if sender.try_send(Ok(frame)).is_err() {
            return false;
        }
    }
    true
}

/// Destroys the stream of a connection that did not get authenticated, whatever ends the
/// attempt. A stream only dropped goes on delivering, and keeps its `max_peers` slot, for up to
/// 30 s.
struct Unauthenticated(Option<UdxStreamHandle>);

impl Drop for Unauthenticated {
    fn drop(&mut self) {
        if let Some(stream) = self.0.take() {
            stream.destroy();
        }
    }
}

/// The projects to announce, with `POSITIONS_V1` behind them when the list has room for it.
fn announced_projects(projects: &[String]) -> (Vec<String>, bool) {
    let capable = projects.len() < HELLO_PROJECTS && !projects.iter().any(|id| id == POSITIONS_V1);
    let mut announced = projects.to_vec();
    if capable {
        announced.push(POSITIONS_V1.to_owned());
    }
    (announced, capable)
}

/// Whether the capability was agreed; the reserved id then leaves the peer's project list.
fn negotiate_positions(capable: bool, remote: &mut Vec<String>) -> bool {
    let agreed = capable && remote.iter().any(|id| id == POSITIONS_V1);
    if agreed {
        remote.retain(|id| id != POSITIONS_V1);
    }
    agreed
}

pub async fn authenticate_connection(
    connection: SwarmConnection,
    identity: &Identity,
    local_noise: [u8; 32],
    projects: &[String],
) -> Result<PeerSession, NetError> {
    let remote_noise = *connection.remote_public_key();
    let topics = connection.peer_topics();
    let topic_updates = topics.subscribe();
    let stream_handle = connection.peer.stream.get_ref().handle();
    let mut unauthenticated = Unauthenticated(Some(stream_handle.clone()));
    let mut stream = connection.peer.stream;

    let (announced, capable) = announced_projects(projects);
    let hello = hello_now(identity, &local_noise, &announced)?;
    let hello_bytes = encode_frame(&hello)?;
    let mut decoder = FrameDecoder::default();
    let mut authenticated = tokio::time::timeout(HELLO_TIMEOUT, async {
        for chunk in hello_bytes.chunks(WRITE_CHUNK) {
            stream.write(chunk).await.map_err(stream_error)?;
        }
        loop {
            let bytes = stream.read().await.map_err(stream_error)?.ok_or_else(|| {
                NetError::new(503, "peer_disconnected", "El peer se desconectó sin hello")
            })?;
            if let Some(hello) = decoder.push_hello(&bytes)? {
                return verify_hello(&hello.value, &remote_noise);
            }
        }
    })
    .await
    .map_err(|_| NetError::new(408, "hello_timeout", "El peer no envió hello a tiempo"))??;
    unauthenticated.0 = None;

    let (mut reader, writer) = stream.into_split();
    let (outbound, outgoing) = mpsc::channel::<Outbound>(MAX_PENDING_FRAMES);
    // One slot beyond the frame bound for the error that ends the connection.
    let (incoming, inbound) = mpsc::channel(MAX_PENDING_FRAMES + 1);
    let pending = Arc::new(Pending::default());

    let writer_task = tokio::spawn(write_frames(
        outgoing,
        StreamSink {
            writer,
            stream: stream_handle.clone(),
        },
    ));

    let reader_stream = stream_handle.clone();
    let reader_pending = Arc::clone(&pending);
    let reader_task = tokio::spawn(async move {
        // Bytes that arrived behind the `hello`.
        let mut block = Vec::new();
        loop {
            let failure = match reader_pending.decode(&mut decoder, &block) {
                Ok(decoded) => {
                    if !deliver(&incoming, &reader_pending, decoded.frames) {
                        return;
                    }
                    if let Some(invalid) = decoded.invalid {
                        let _ = incoming.send(Err(invalid)).await;
                        return;
                    }
                    match reader.read().await {
                        Ok(Some(bytes)) => {
                            block = bytes;
                            continue;
                        }
                        Ok(None) => return,
                        Err(error) => stream_error(error),
                    }
                }
                Err(error) => error,
            };
            reader_stream.destroy();
            let _ = incoming.send(Err(failure)).await;
            return;
        }
    });

    let positions = negotiate_positions(capable, &mut authenticated.projects);
    Ok(PeerSession {
        identity: authenticated.identity,
        projects: authenticated.projects,
        positions,
        local_noise: hex::encode(local_noise),
        remote_noise: hex::encode(remote_noise),
        sender: PeerSender {
            topics,
            outbound,
            stream: stream_handle,
        },
        topic_updates,
        inbound,
        pending,
        reader: Some(reader_task),
        writer: Some(writer_task),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Written {
        bytes: Vec<u8>,
        destroyed: bool,
    }

    struct Recorder {
        written: Arc<std::sync::Mutex<Written>>,
        member: Arc<std::sync::atomic::AtomicBool>,
        revoke_after_write: bool,
    }

    impl FrameSink for Recorder {
        fn write<'a>(&'a mut self, chunk: &'a [u8]) -> NetFuture<'a, ()> {
            Box::pin(async move {
                if let Ok(mut written) = self.written.lock() {
                    written.bytes.extend_from_slice(chunk);
                }
                if self.revoke_after_write {
                    self.member.store(false, Ordering::Release);
                }
                Ok(())
            })
        }

        fn destroy(&self) {
            if let Ok(mut written) = self.written.lock() {
                written.destroyed = true;
            }
        }
    }

    type Completion = oneshot::Receiver<Result<(), NetError>>;

    fn queued(bytes: Vec<u8>, gate: Option<SendGate>) -> (Outbound, Completion) {
        let (completed, result) = oneshot::channel();
        (
            Outbound {
                bytes,
                gate,
                completed,
            },
            result,
        )
    }

    fn gate(member: &Arc<std::sync::atomic::AtomicBool>) -> SendGate {
        let member = Arc::clone(member);
        Arc::new(move || {
            let member = Arc::clone(&member);
            Box::pin(async move { Ok(member.load(Ordering::Acquire)) })
        })
    }

    #[tokio::test]
    async fn frames_queued_for_a_removed_member_are_not_written() {
        let written = Arc::new(std::sync::Mutex::new(Written::default()));
        let member = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (outbound, outgoing) = mpsc::channel(8);
        let (first, first_done) = queued(b"a\n".to_vec(), Some(gate(&member)));
        let (second, second_done) = queued(b"b\n".to_vec(), Some(gate(&member)));
        let (third, third_done) = queued(b"c\n".to_vec(), None);
        for frame in [first, second, third] {
            assert!(outbound.send(frame).await.is_ok());
        }
        drop(outbound);
        write_frames(
            outgoing,
            Recorder {
                written: Arc::clone(&written),
                member: Arc::clone(&member),
                revoke_after_write: true,
            },
        )
        .await;
        assert!(matches!(first_done.await, Ok(Ok(()))));
        assert!(matches!(second_done.await, Ok(Err(error)) if error.status == 403));
        assert!(matches!(third_done.await, Ok(Ok(()))));
        let written = written
            .lock()
            .map(|written| (written.bytes.clone(), written.destroyed));
        assert!(matches!(written, Ok((bytes, false)) if bytes == b"a\nc\n"));
    }

    #[tokio::test]
    async fn a_removal_between_chunks_ends_the_connection() {
        let written = Arc::new(std::sync::Mutex::new(Written::default()));
        let member = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (outbound, outgoing) = mpsc::channel(8);
        let (large, large_done) = queued(vec![b'x'; WRITE_CHUNK * 2], Some(gate(&member)));
        let (next, next_done) = queued(b"c\n".to_vec(), None);
        for frame in [large, next] {
            assert!(outbound.send(frame).await.is_ok());
        }
        write_frames(
            outgoing,
            Recorder {
                written: Arc::clone(&written),
                member: Arc::clone(&member),
                revoke_after_write: true,
            },
        )
        .await;
        assert!(matches!(large_done.await, Ok(Err(error)) if error.status == 403));
        assert!(next_done.await.is_err());
        let written = written
            .lock()
            .map(|written| (written.bytes.len(), written.destroyed));
        assert!(matches!(written, Ok((WRITE_CHUNK, true))));
    }

    #[test]
    fn positions_are_agreed_only_when_both_hubs_announce_them() {
        let project = "00000000-0000-4000-8000-000000000001".to_owned();
        let (announced, capable) = announced_projects(std::slice::from_ref(&project));
        assert!(capable);
        assert_eq!(announced, vec![project.clone(), POSITIONS_V1.to_owned()]);

        let mut remote = vec![POSITIONS_V1.to_owned(), project.clone()];
        assert!(negotiate_positions(capable, &mut remote));
        assert_eq!(remote, vec![project.clone()]);

        let mut older = vec![project.clone()];
        assert!(!negotiate_positions(capable, &mut older));
        assert_eq!(older, vec![project.clone()]);

        let full = vec![project.clone(); HELLO_PROJECTS];
        let (announced, capable) = announced_projects(&full);
        assert!(!capable);
        assert_eq!(announced.len(), HELLO_PROJECTS);
        let mut remote = vec![POSITIONS_V1.to_owned()];
        assert!(!negotiate_positions(capable, &mut remote));
        assert_eq!(remote, vec![POSITIONS_V1.to_owned()]);
    }

    #[test]
    fn generic_send_rejects_join_frames() {
        let join = JsValue::Object(vec![("type".into(), JsValue::String("ih_join".into()))]);
        let have = JsValue::Object(vec![("type".into(), JsValue::String("ih_have".into()))]);
        assert!(generic_send_allowed(&join).is_err());
        assert!(generic_send_allowed(&have).is_ok());
    }

    #[test]
    fn join_requires_the_exact_discovery_topic() {
        let project = [1u8; 32];
        let join = [2u8; 32];
        assert!(require_join_topic(&[project], &join).is_err());
        assert!(require_join_topic(&[project, join], &join).is_ok());
    }

    #[test]
    fn received_frame_releases_queue_bytes_on_drop() {
        let pending = Arc::new(Pending::default());
        pending.add(40);
        let received = ReceivedFrame {
            frame: DecodedFrame {
                value: JsValue::Null,
                bytes: 40,
            },
            pending: Arc::clone(&pending),
        };
        assert_eq!(pending.bytes.load(Ordering::Acquire), 40);
        drop(received);
        assert_eq!(pending.bytes.load(Ordering::Acquire), 0);
        assert_eq!(pending.frames.load(Ordering::Acquire), 0);
    }
}
