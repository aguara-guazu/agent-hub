//! Per-type and per-peer bounds of the inter-hub protocol, as in `interhub/transport.ts`.

use hub_js::JsValue;

use crate::{MAX_FRAME, NetError};

/// `ih_join` requests one peer identity may send inside a sliding minute.
pub const JOIN_ATTEMPTS_PER_MINUTE: usize = 10;
/// `ih_join` requests accepted for evaluation on one connection.
pub const JOIN_ATTEMPTS_PER_CONNECTION: u32 = 20;

pub(crate) const JOIN_LIMIT: usize = 4_096;
pub(crate) const JOIN_RESULT_LIMIT: usize = 262_144;
pub(crate) const HAVE_LIMIT: usize = 128_000;
pub(crate) const PULL_LIMIT: usize = 1_024;
pub(crate) const PAGE_LIMIT: usize = 2_000_000;
pub(crate) const PROJECT_RESULT_LIMIT: usize = 4_096;

/// Largest line, without its newline, accepted for an `ih_` frame; `None` for an unknown type.
/// Only a version 2 join result may use the full frame size, to carry the project package.
pub fn frame_limit(frame: &JsValue) -> Option<usize> {
    let kind = frame.get("type")?.as_str_units()?.to_utf8()?;
    Some(match kind.as_str() {
        "ih_join" => JOIN_LIMIT,
        "ih_join_result" if matches!(frame.get("version"), Some(JsValue::Number(version)) if *version == 2.0) => {
            MAX_FRAME
        }
        "ih_join_result" => JOIN_RESULT_LIMIT,
        "ih_have" => HAVE_LIMIT,
        "ih_pull" => PULL_LIMIT,
        "ih_page" => PAGE_LIMIT,
        "ih_project_offer" => MAX_FRAME,
        "ih_project_result" => PROJECT_RESULT_LIMIT,
        _ => return None,
    })
}

/// Unknown or oversized frames are protocol violations; the caller closes the connection.
pub fn check_frame(frame: &JsValue, bytes: usize) -> Result<(), NetError> {
    match frame_limit(frame) {
        Some(limit) if bytes <= limit => Ok(()),
        _ => Err(NetError::invalid(
            "frame_invalid",
            "Mensaje inter-hub inválido",
        )),
    }
}
