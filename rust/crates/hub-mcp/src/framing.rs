//! Newline-delimited messages of the stdio transport.

use crate::jsonrpc::{InvalidMessage, Message};

/// Unread bytes a peer may accumulate; past it the connection ends.
pub const MAX_BUFFER_BYTES: usize = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferOverflow;

impl std::fmt::Display for BufferOverflow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "ReadBuffer exceeded maximum size of {MAX_BUFFER_BYTES} bytes"
        )
    }
}

impl std::error::Error for BufferOverflow {}

#[derive(Default)]
pub struct ReadBuffer {
    bytes: Vec<u8>,
    start: usize,
    /// Up to where there is no line end after `start`.
    searched: usize,
}

impl ReadBuffer {
    pub fn append(&mut self, chunk: &[u8]) -> Result<(), BufferOverflow> {
        self.bytes.drain(..self.start);
        self.searched = self.searched.saturating_sub(self.start);
        self.start = 0;
        if self.bytes.len() + chunk.len() > MAX_BUFFER_BYTES {
            self.bytes = Vec::new();
            self.searched = 0;
            return Err(BufferOverflow);
        }
        self.bytes.extend_from_slice(chunk);
        Ok(())
    }

    /// The next complete line. An invalid line is consumed and reported; reading can go on.
    pub fn next_message(&mut self) -> Option<Result<Message, InvalidMessage>> {
        let from = self.searched.max(self.start);
        let unread = self.bytes.get(from..)?;
        let Some(offset) = unread.iter().position(|byte| *byte == b'\n') else {
            self.searched = self.bytes.len();
            return None;
        };
        let end = from + offset;
        let line = self.bytes.get(self.start..end)?;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let message = Message::parse(&String::from_utf8_lossy(line));
        self.start = end + 1;
        Some(message)
    }
}

#[cfg(test)]
mod tests;
