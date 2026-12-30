use hub_js::{JsValue, stringify};

use crate::NetError;

pub const MAX_FRAME: usize = 55_000_000;
pub const MAX_ENVELOPE_BYTES: usize = 96_000;
/// Frames one connection may have decoded and not yet released, as in 1.0.x.
pub const MAX_PENDING_FRAMES: usize = 32;
/// Payload bytes of those frames.
pub const MAX_QUEUED_BYTES: usize = MAX_FRAME * 2;
/// Bound of the first line of a connection. The largest `hello` 1.0.x accepts, with 1000 project
/// ids and a 120 unit name, stays under 45 kB.
pub const MAX_HELLO_BYTES: usize = 65_536;

/// Read buffer kept between blocks once a large frame has been taken out of it.
const RETAINED_CAPACITY: usize = 1_048_576;

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedFrame {
    pub value: JsValue,
    pub bytes: usize,
}

/// The frames of one block, up to the first line that is not valid JSON.
pub(crate) struct Block {
    pub(crate) frames: Vec<DecodedFrame>,
    pub(crate) invalid: Option<NetError>,
}

/// Splits a byte stream into newline terminated JSON frames. The cost of a block is linear in its
/// size, and decoding stops at the first bound it crosses.
#[derive(Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
    /// Leading bytes of `buffer` already known to hold no newline.
    scanned: usize,
}

impl FrameDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<JsValue>, NetError> {
        Ok(self
            .push_sized(bytes)?
            .into_iter()
            .map(|frame| frame.value)
            .collect())
    }

    /// Decodes a block for a connection with nothing pending.
    pub fn push_sized(&mut self, bytes: &[u8]) -> Result<Vec<DecodedFrame>, NetError> {
        let block = self.push_within(bytes, MAX_PENDING_FRAMES, MAX_QUEUED_BYTES)?;
        block.invalid.map_or(Ok(block.frames), Err)
    }

    /// `frames` and `queued_bytes` are what the connection can still accept. The bounds are
    /// checked over every line of the block before any is parsed, and a block over them yields
    /// no frame. An error, or an invalid line, leaves the decoder unusable: the connection has
    /// to be closed.
    pub(crate) fn push_within(
        &mut self,
        bytes: &[u8],
        frames: usize,
        queued_bytes: usize,
    ) -> Result<Block, NetError> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() > MAX_FRAME {
            return Err(frame_too_large());
        }
        let mut lines = Vec::new();
        let mut start = 0;
        let mut room = queued_bytes;
        while let Some(end) = self.newline() {
            let length = end - start;
            if lines.len() == frames || length > room {
                return Err(NetError::new(
                    413,
                    "frame_queue_full",
                    "El peer acumuló demasiados datos sin procesar",
                ));
            }
            room -= length;
            lines.push(start..end);
            start = end + 1;
            self.scanned = start;
        }
        let mut block = Block {
            frames: Vec::with_capacity(lines.len()),
            invalid: None,
        };
        for line in lines {
            match parse_line(&self.buffer[line]) {
                Ok(frame) => block.frames.push(frame),
                Err(error) => {
                    block.invalid = Some(error);
                    break;
                }
            }
        }
        self.consume(start);
        Ok(block)
    }

    /// Takes only the first frame, bounded by `MAX_HELLO_BYTES`; what follows it stays buffered
    /// until the peer is verified.
    pub(crate) fn push_hello(&mut self, bytes: &[u8]) -> Result<Option<DecodedFrame>, NetError> {
        self.buffer.extend_from_slice(bytes);
        let Some(end) = self.newline() else {
            return if self.buffer.len() > MAX_HELLO_BYTES {
                Err(frame_too_large())
            } else {
                Ok(None)
            };
        };
        if end > MAX_HELLO_BYTES {
            return Err(frame_too_large());
        }
        let hello = parse_line(&self.buffer[..end])?;
        self.consume(end + 1);
        Ok(Some(hello))
    }

    fn newline(&mut self) -> Option<usize> {
        let found = self.buffer[self.scanned..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| self.scanned + offset);
        if found.is_none() {
            self.scanned = self.buffer.len();
        }
        found
    }

    fn consume(&mut self, taken: usize) {
        if taken == 0 {
            return;
        }
        self.buffer.drain(..taken);
        self.scanned = self.scanned.saturating_sub(taken);
        if self.buffer.capacity() > RETAINED_CAPACITY && self.buffer.len() < RETAINED_CAPACITY {
            self.buffer.shrink_to(RETAINED_CAPACITY);
        }
    }
}

fn parse_line(line: &[u8]) -> Result<DecodedFrame, NetError> {
    let invalid = || NetError::invalid("frame_invalid", "JSON P2P inválido");
    let text = std::str::from_utf8(line).map_err(|_| invalid())?;
    Ok(DecodedFrame {
        value: hub_js::parse(text).map_err(|_| invalid())?,
        bytes: line.len(),
    })
}

fn frame_too_large() -> NetError {
    NetError::new(
        413,
        "frame_too_large",
        "El aporte supera el tamaño de transferencia permitido",
    )
}

pub fn encode_frame(value: &JsValue) -> Result<Vec<u8>, NetError> {
    let mut bytes = stringify(value).into_bytes();
    bytes.push(b'\n');
    if bytes.len() > MAX_FRAME {
        return Err(frame_too_large());
    }
    Ok(bytes)
}
