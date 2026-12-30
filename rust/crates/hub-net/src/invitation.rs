use std::io::{Read, Write};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use brotli::enc::BrotliEncoderParams;
use brotli::enc::backward_references::BrotliEncoderMode;
use brotli::{CompressorWriter, Decompressor};
use hub_contracts::Secret;
use hub_js::JsValue;
use zeroize::Zeroizing;

use crate::NetError;

pub const INVITATION_PREFIX: &str = "ahinv1.";
pub const MAX_INVITATION_BYTES: usize = 32 * 1024 * 1024;
const MAX_CODE_CHARS: usize = (MAX_INVITATION_BYTES * 4).div_ceil(3) + 1024 * 1024;
const INVALID: &str =
    "El código de invitación no es válido o está incompleto; cópialo completo de nuevo";
const OVERSIZED: &str = "La invitación supera el tamaño máximo admitido";
const MULTIPLE: &str = "El texto contiene más de un código de invitación; pega solo uno";

fn invalid(code: &'static str, message: &'static str) -> NetError {
    NetError::invalid(code, message)
}

fn invisible(character: char) -> bool {
    character.is_whitespace()
        || matches!(character, '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}')
}

fn leading_noise(character: char) -> bool {
    invisible(character)
        || matches!(
            character,
            '"' | '\'' | '`' | '\u{201c}' | '\u{201d}' | '\u{2018}' | '\u{2019}'
        )
}

pub fn encode_invitation(packet: &JsValue) -> Result<Secret, NetError> {
    let json = hub_js::stringify(packet);
    if json.len() > MAX_INVITATION_BYTES {
        return Err(invalid("invitation_too_large", OVERSIZED));
    }
    let mut params = BrotliEncoderParams {
        quality: 11,
        lgwin: 22,
        mode: BrotliEncoderMode::BROTLI_MODE_TEXT,
        size_hint: json.len(),
        ..BrotliEncoderParams::default()
    };
    params.lgblock = 0;
    let mut compressed = Vec::new();
    let mut writer = CompressorWriter::with_params(&mut compressed, 4096, &params);
    writer
        .write_all(json.as_bytes())
        .and_then(|_| writer.flush())
        .map_err(|_| invalid("invitation_invalid", INVALID))?;
    drop(writer);
    Ok(Secret::new(format!(
        "{INVITATION_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(compressed)
    )))
}

pub fn decode_invitation(input: &Secret) -> Result<JsValue, NetError> {
    let source = input.expose();
    let text = source.trim_start_matches(leading_noise);
    if text.starts_with('{') {
        let end = text.rfind('}').map_or(text.len(), |index| index + 1);
        return hub_js::parse(&text[..end]).map_err(|_| invalid("invitation_invalid", INVALID));
    }
    if text.chars().count() > MAX_CODE_CHARS {
        return Err(invalid("invitation_too_large", OVERSIZED));
    }
    let compact = text
        .chars()
        .filter(|character| !invisible(*character))
        .collect::<String>();
    if compact.matches(INVITATION_PREFIX).count() > 1 {
        return Err(invalid("invitation_multiple", MULTIPLE));
    }
    let start = compact
        .find(INVITATION_PREFIX)
        .map(|index| index + INVITATION_PREFIX.len())
        .ok_or_else(|| invalid("invitation_invalid", INVALID))?;
    let encoded = compact[start..]
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        .collect::<Vec<_>>();
    if encoded.is_empty() {
        return Err(invalid("invitation_invalid", INVALID));
    }
    let encoded =
        std::str::from_utf8(&encoded).map_err(|_| invalid("invitation_invalid", INVALID))?;
    let compressed = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| invalid("invitation_invalid", INVALID))?,
    );
    if compressed.is_empty() {
        return Err(invalid("invitation_invalid", INVALID));
    }
    let mut decoder = Decompressor::new(compressed.as_slice(), 4096);
    let mut json = Zeroizing::new(Vec::new());
    decoder
        .by_ref()
        .take((MAX_INVITATION_BYTES + 1) as u64)
        .read_to_end(&mut json)
        .map_err(|_| invalid("invitation_invalid", INVALID))?;
    if json.len() > MAX_INVITATION_BYTES {
        return Err(invalid("invitation_too_large", OVERSIZED));
    }
    let text =
        std::str::from_utf8(json.as_slice()).map_err(|_| invalid("invitation_invalid", INVALID))?;
    hub_js::parse(text).map_err(|_| invalid("invitation_invalid", INVALID))
}
