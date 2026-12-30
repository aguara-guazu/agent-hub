//! The roster a creator hub hands to a hub that proved the code, checked as `completeJoin` of
//! 1.0.x does before the local channel is touched.

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsString, JsValue, parse_date};

use crate::protocol::identity_from_value;
use crate::{NetError, verify};

const FUTURE_SKEW_MS: i64 = 300_000;

fn refused() -> NetError {
    NetError::new(
        403,
        "join_roster_invalid",
        "Respuesta del hub creador inválida",
    )
}

fn text(value: &JsValue, key: &str) -> Result<String, NetError> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .and_then(JsString::to_utf8)
        .ok_or_else(refused)
}

/// `roster` already has the shape of the schema. It must be signed by `creator` and list both
/// that hub and this one.
pub(crate) fn verify_roster(
    roster: &JsValue,
    creator: &InterhubPeerIdentity,
    local_hub_id: &str,
    now_ms: i64,
) -> Result<(), NetError> {
    let JsValue::Object(entries) = roster else {
        return Err(refused());
    };
    let unsigned = JsValue::Object(
        entries
            .iter()
            .filter(|(key, _)| key.to_utf8().as_deref() != Some("signature"))
            .cloned()
            .collect(),
    );
    let channel = roster.get("channel").ok_or_else(refused)?;
    if text(channel, "creator_hub_id")? != creator.id
        || !verify(&unsigned, &text(roster, "signature")?, creator)
        || parse_date(&text(roster, "issued_at")?)
            .is_none_or(|issued| issued > now_ms.saturating_add(FUTURE_SKEW_MS))
    {
        return Err(refused());
    }
    let Some(JsValue::Array(members)) = roster.get("members") else {
        return Err(refused());
    };
    let (mut local_listed, mut creator_listed) = (false, false);
    for member in members {
        let identity = member.get("peer_identity").ok_or_else(refused)?;
        let identity = identity_from_value(identity, "join_roster_invalid")?;
        let hub_id = text(member, "hub_id")?;
        if hub_id != identity.id {
            return Err(refused());
        }
        local_listed |= hub_id == local_hub_id;
        creator_listed |= hub_id == creator.id;
    }
    if local_listed && creator_listed {
        Ok(())
    } else {
        Err(refused())
    }
}
