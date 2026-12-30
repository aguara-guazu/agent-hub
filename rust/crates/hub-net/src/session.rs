use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::JsValue;
use libudx::UdxStreamHandle;
use peeroxide::{PeerTopics, SwarmConnection};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::{
    DecodedFrame, FrameDecoder, Identity, MAX_FRAME, NetError, encode_frame, hello_now,
    verify_hello,
};

const WRITE_CHUNK: usize = 1_048_576;
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PENDING_FRAMES: usize = 32;
const MAX_QUEUED_BYTES: usize = MAX_FRAME * 2;

struct Outbound {
    bytes: Vec<u8>,
    completed: oneshot::Sender<Result<(), NetError>>,
}

pub struct ReceivedFrame {
    frame: DecodedFrame,
    queued_bytes: Arc<AtomicUsize>,
}

impl ReceivedFrame {
    fn new(frame: DecodedFrame, queued_bytes: Arc<AtomicUsize>) -> Self {
        Self {
            frame,
            queued_bytes,
        }
    }
}

impl std::ops::Deref for ReceivedFrame {
    type Target = DecodedFrame;

    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

impl Drop for ReceivedFrame {
    fn drop(&mut self) {
        self.queued_bytes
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

pub struct PeerSession {
    pub identity: InterhubPeerIdentity,
    pub projects: Vec<String>,
    pub local_noise: String,
    pub remote_noise: String,
    topics: PeerTopics,
    topic_updates: tokio::sync::watch::Receiver<u64>,
    outbound: mpsc::Sender<Outbound>,
    inbound: mpsc::Receiver<Result<DecodedFrame, NetError>>,
    queued_bytes: Arc<AtomicUsize>,
    stream: UdxStreamHandle,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
}

impl PeerSession {
    pub async fn send(&self, value: &JsValue) -> Result<(), NetError> {
        generic_send_allowed(value)?;
        self.send_unchecked(value).await
    }

    async fn send_unchecked(&self, value: &JsValue) -> Result<(), NetError> {
        let bytes = encode_frame(value)?;
        let (completed, result) = oneshot::channel();
        self.outbound
            .send(Outbound { bytes, completed })
            .await
            .map_err(|_| NetError::new(503, "peer_disconnected", "El peer se desconectó"))?;
        result
            .await
            .map_err(|_| NetError::new(503, "peer_disconnected", "El peer se desconectó"))?
    }

    pub fn topics(&self) -> Vec<[u8; 32]> {
        self.topics.snapshot()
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
        self.send_unchecked(value).await
    }

    pub async fn next_frame(&mut self) -> Result<Option<ReceivedFrame>, NetError> {
        match self.inbound.recv().await {
            Some(Ok(frame)) => Ok(Some(ReceivedFrame::new(
                frame,
                Arc::clone(&self.queued_bytes),
            ))),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }

    pub fn closed(&self) -> bool {
        self.stream.is_closed()
    }

    pub async fn close(mut self) {
        self.stream.destroy();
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
        self.stream.destroy();
        if let Some(task) = &self.reader {
            task.abort();
        }
        if let Some(task) = &self.writer {
            task.abort();
        }
    }
}

fn stream_error(error: impl std::fmt::Display) -> NetError {
    NetError::new(503, "peer_disconnected", error.to_string())
}

async fn queue_frame(
    sender: &mpsc::Sender<Result<DecodedFrame, NetError>>,
    queued: &AtomicUsize,
    frame: DecodedFrame,
) -> Result<(), NetError> {
    let previous = queued.fetch_add(frame.bytes, Ordering::AcqRel);
    if previous.saturating_add(frame.bytes) > MAX_QUEUED_BYTES {
        queued.fetch_sub(frame.bytes, Ordering::AcqRel);
        return Err(NetError::new(
            413,
            "frame_queue_full",
            "El peer acumuló demasiados datos sin procesar",
        ));
    }
    let bytes = frame.bytes;
    if sender.send(Ok(frame)).await.is_err() {
        queued.fetch_sub(bytes, Ordering::AcqRel);
        return Err(NetError::new(
            503,
            "peer_disconnected",
            "El receptor de frames se cerró",
        ));
    }
    Ok(())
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
    let mut stream = connection.peer.stream;

    let hello = hello_now(identity, &local_noise, projects)?;
    let hello_bytes = encode_frame(&hello)?;
    for chunk in hello_bytes.chunks(WRITE_CHUNK) {
        stream.write(chunk).await.map_err(stream_error)?;
    }

    let mut decoder = FrameDecoder::default();
    let (authenticated, pending) = tokio::time::timeout(HELLO_TIMEOUT, async {
        loop {
            let bytes = stream.read().await.map_err(stream_error)?.ok_or_else(|| {
                NetError::new(503, "peer_disconnected", "El peer se desconectó sin hello")
            })?;
            let mut frames = decoder.push_sized(&bytes)?;
            if frames.is_empty() {
                continue;
            }
            let hello = frames.remove(0);
            let authenticated = verify_hello(&hello.value, &remote_noise)?;
            return Ok::<_, NetError>((authenticated, frames));
        }
    })
    .await
    .map_err(|_| NetError::new(408, "hello_timeout", "El peer no envió hello a tiempo"))??;

    let (mut reader, mut writer) = stream.into_split();
    let (outbound, mut outgoing) = mpsc::channel::<Outbound>(MAX_PENDING_FRAMES);
    let (incoming, inbound) = mpsc::channel(MAX_PENDING_FRAMES);
    let queued_bytes = Arc::new(AtomicUsize::new(0));

    let writer_stream = stream_handle.clone();
    let writer_task = tokio::spawn(async move {
        while let Some(outbound) = outgoing.recv().await {
            let mut result = Ok(());
            for chunk in outbound.bytes.chunks(WRITE_CHUNK) {
                if let Err(error) = writer.write(chunk).await {
                    result = Err(stream_error(error));
                    break;
                }
            }
            let failed = result.is_err();
            let _ = outbound.completed.send(result);
            if failed {
                writer_stream.destroy();
                return;
            }
        }
    });

    let reader_stream = stream_handle.clone();
    let reader_queued = Arc::clone(&queued_bytes);
    let reader_task = tokio::spawn(async move {
        for frame in pending {
            if let Err(error) = queue_frame(&incoming, &reader_queued, frame).await {
                let _ = incoming.send(Err(error)).await;
                reader_stream.destroy();
                return;
            }
        }
        loop {
            let bytes = match reader.read().await {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return,
                Err(error) => {
                    let _ = incoming.send(Err(stream_error(error))).await;
                    reader_stream.destroy();
                    return;
                }
            };
            let frames = match decoder.push_sized(&bytes) {
                Ok(frames) => frames,
                Err(error) => {
                    let _ = incoming.send(Err(error)).await;
                    reader_stream.destroy();
                    return;
                }
            };
            for frame in frames {
                if let Err(error) = queue_frame(&incoming, &reader_queued, frame).await {
                    let _ = incoming.send(Err(error)).await;
                    reader_stream.destroy();
                    return;
                }
            }
        }
    });

    Ok(PeerSession {
        identity: authenticated.identity,
        projects: authenticated.projects,
        local_noise: hex::encode(local_noise),
        remote_noise: hex::encode(remote_noise),
        topics,
        topic_updates,
        outbound,
        inbound,
        queued_bytes,
        stream: stream_handle,
        reader: Some(reader_task),
        writer: Some(writer_task),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let queued = Arc::new(AtomicUsize::new(40));
        let received = ReceivedFrame::new(
            DecodedFrame {
                value: JsValue::Null,
                bytes: 40,
            },
            Arc::clone(&queued),
        );
        assert_eq!(queued.load(Ordering::Acquire), 40);
        drop(received);
        assert_eq!(queued.load(Ordering::Acquire), 0);
    }
}
