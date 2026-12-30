use hub_js::{JsValue, stringify};

use crate::NetError;

pub const MAX_FRAME: usize = 55_000_000;
pub const MAX_ENVELOPE_BYTES: usize = 96_000;

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedFrame {
    pub value: JsValue,
    pub bytes: usize,
}

#[derive(Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
}

impl FrameDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<JsValue>, NetError> {
        Ok(self
            .push_sized(bytes)?
            .into_iter()
            .map(|frame| frame.value)
            .collect())
    }

    pub fn push_sized(&mut self, bytes: &[u8]) -> Result<Vec<DecodedFrame>, NetError> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() > MAX_FRAME {
            return Err(NetError::new(
                413,
                "frame_too_large",
                "El aporte supera el tamaño de transferencia permitido",
            ));
        }
        let mut frames = Vec::new();
        while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line = self.buffer.drain(..=end).collect::<Vec<_>>();
            let payload_bytes = line.len().saturating_sub(1);
            let text = std::str::from_utf8(&line[..payload_bytes])
                .map_err(|_| NetError::invalid("frame_invalid", "JSON P2P inválido"))?;
            frames.push(DecodedFrame {
                value: hub_js::parse(text)
                    .map_err(|_| NetError::invalid("frame_invalid", "JSON P2P inválido"))?,
                bytes: payload_bytes,
            });
        }
        Ok(frames)
    }
}

pub fn encode_frame(value: &JsValue) -> Result<Vec<u8>, NetError> {
    let mut bytes = stringify(value).into_bytes();
    bytes.push(b'\n');
    if bytes.len() > MAX_FRAME {
        return Err(NetError::new(
            413,
            "frame_too_large",
            "El aporte supera el tamaño de transferencia permitido",
        ));
    }
    Ok(bytes)
}
