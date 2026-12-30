//! The stdio transport over any byte stream pair.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::framing::ReadBuffer;
use crate::peer::CHANNEL_CAPACITY;
use crate::transport::{Channels, Incoming};

/// Channels of a transport and the task that writes; awaiting it flushes what was queued.
pub struct Stdio {
    pub channels: Channels,
    pub writer: JoinHandle<()>,
}

/// Invalid lines are skipped. The incoming side ends at end of input or past the buffer limit.
pub fn stdio<R, W>(mut reader: R, mut writer: W) -> Stdio
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (outgoing, mut to_write) = mpsc::channel::<crate::jsonrpc::Message>(CHANNEL_CAPACITY);
    let (deliver, incoming) = mpsc::channel(CHANNEL_CAPACITY);
    let writer = tokio::spawn(async move {
        while let Some(message) = to_write.recv().await {
            let mut line = message.serialize();
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut buffer = ReadBuffer::default();
        let mut chunk = vec![0; 64 * 1024];
        loop {
            let read = tokio::select! {
                read = reader.read(&mut chunk) => read,
                () = deliver.closed() => break,
            };
            let Ok(read @ 1..) = read else { break };
            let Some(bytes) = chunk.get(..read) else {
                break;
            };
            if buffer.append(bytes).is_err() {
                break;
            }
            while let Some(message) = buffer.next_message() {
                if let Ok(message) = message
                    && deliver.send(Incoming::Message(message)).await.is_err()
                {
                    return;
                }
            }
        }
    });
    Stdio {
        channels: Channels { outgoing, incoming },
        writer,
    }
}
