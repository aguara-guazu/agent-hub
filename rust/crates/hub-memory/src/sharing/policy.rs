//! Chain of administration policies of a shared project, as `sharing/projects.ts` accepts it.
//! Documents are handled as they were signed: their digests and signatures cover every property.

use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsString, JsValue};
use hub_net::{digest, verify};

use crate::data::{object, string, truthy};
use crate::error::Result;
use hub_contracts::error::check;

/// Lifetime of a membership that was not renewed. Owners do not expire.
pub const LEASE_MS: i64 = 14 * 24 * 60 * 60 * 1000;
const CLOCK_WINDOW_MS: i64 = 300_000;

pub(crate) fn field<'a>(value: &'a JsValue, key: &str) -> &'a JsValue {
    value.get(key).unwrap_or(&JsValue::Null)
}

/// Empty when the property is not a string.
pub(crate) fn text_of(value: &JsValue, key: &str) -> String {
    string(value.get(key)).unwrap_or_default()
}

pub(crate) fn items<'a>(value: &'a JsValue, key: &str) -> &'a [JsValue] {
    match value.get(key) {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

/// `Date.parse`; `None` where JavaScript gives `NaN`.
pub(crate) fn time(value: &JsValue, key: &str) -> Option<i64> {
    hub_js::parse_date(&text_of(value, key))
}

pub(crate) fn member_id(member: &JsValue) -> String {
    text_of(field(member, "identity"), "id")
}

pub(crate) fn member<'a>(policy: &'a JsValue, hub: &str) -> Option<&'a JsValue> {
    items(policy, "members")
        .iter()
        .find(|member| member_id(member) == hub)
}

pub(crate) fn role(member: &JsValue) -> String {
    text_of(member, "role")
}

/// `active(member, now)`.
pub(crate) fn active(member: Option<&JsValue>, at: i64) -> bool {
    member.is_some_and(|member| {
        !truthy(member.get("revoked"))
            && (role(member) == "owner"
                || time(member, "expires_at").is_some_and(|expires| expires > at))
    })
}

pub(crate) fn identity_of(value: &JsValue) -> InterhubPeerIdentity {
    InterhubPeerIdentity {
        id: text_of(value, "id"),
        signing: text_of(value, "signing"),
        encryption: text_of(value, "encryption"),
        name: text_of(value, "name"),
    }
}

/// `publicIdentity`, in the property order of its schema.
pub(crate) fn identity_value(identity: &InterhubPeerIdentity) -> JsValue {
    let text = |text: &str| JsValue::String(text.into());
    object([
        ("id", text(&identity.id)),
        ("signing", text(&identity.signing)),
        ("encryption", text(&identity.encryption)),
        ("name", text(&identity.name)),
    ])
}

/// `withoutSignature`.
pub(crate) fn unsigned(value: &JsValue) -> JsValue {
    let JsValue::Object(entries) = value else {
        return value.clone();
    };
    let signature = JsString::from("signature");
    JsValue::Object(
        entries
            .iter()
            .filter(|(key, _)| *key != signature)
            .cloned()
            .collect(),
    )
}

fn sorted_digest(mut texts: Vec<String>) -> String {
    texts.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let item = |text: &String| JsValue::String(text.as_str().into());
    digest(&JsValue::Array(texts.iter().map(item).collect()))
}

/// `next` as the successor of `previous`, or as the first policy of `genesis`. Both documents have
/// already passed their schema.
pub(crate) fn validate(
    genesis: &JsValue,
    next: &JsValue,
    previous: Option<&JsValue>,
    now_ms: i64,
) -> Result<()> {
    let instant = time(next, "created_at");
    let within = |limit: i64| instant.is_some_and(|instant| instant <= limit);
    let recent = text_of(next, "project") == text_of(genesis, "id")
        && within(now_ms.saturating_add(CLOCK_WINDOW_MS));
    check(recent, "Política inválida", 422)?;
    let instant = instant.unwrap_or_default();
    let members = items(next, "members");
    let mut ids: Vec<String> = members.iter().map(member_id).collect();
    ids.sort_unstable();
    ids.dedup();
    check(ids.len() == members.len(), "Miembro repetido", 422)?;
    let owns = |member: &&JsValue| active(Some(member), instant) && role(member) == "owner";
    check(members.iter().any(|m| owns(&m)), "Falta owner", 422)?;
    let owners: Vec<String> = members.iter().filter(owns).map(member_id).collect();
    let recovery_keys = field(next, "recovery_keys");
    let wrapped = match recovery_keys {
        JsValue::Object(entries) => entries.iter().map(|(k, _)| k.to_string_lossy()).collect(),
        _ => Vec::new(),
    };
    let message = "La recuperación debe estar cifrada exclusivamente para los owners";
    check(
        sorted_digest(wrapped) == sorted_digest(owners),
        message,
        403,
    )?;
    for member in members {
        let (role, expires) = (role(member), field(member, "expires_at"));
        let reader = role != "reader" || !truthy(member.get("invite"));
        check(reader, "Reader no puede invitar", 422)?;
        let lasting = role != "owner" || *expires == JsValue::Null;
        check(lasting, "Owner no vence por inactividad", 422)?;
        let limit = instant.saturating_add(LEASE_MS + 1000);
        let leased = role == "owner"
            || truthy(Some(expires))
                && time(member, "expires_at").is_some_and(|expires| expires <= limit);
        check(leased, "La membresía excede 14 días", 422)?;
    }
    let recovery = field(genesis, "recovery");
    let issuer_id = text_of(next, "issuer");
    let root = issuer_id == text_of(recovery, "id");
    let message = "Sólo la recuperación puede resolver ramas de permisos";
    check(root || items(next, "supersedes").is_empty(), message, 403)?;
    let issuer = previous.and_then(|previous| member(previous, &issuer_id));
    let signer = match (root, previous) {
        (true, _) => Some(recovery),
        (false, Some(_)) => issuer.map(|member| field(member, "identity")),
        (false, None) => Some(field(genesis, "owner")),
    };
    let signed = signer.is_some_and(|signer| {
        verify(
            &unsigned(next),
            &text_of(next, "signature"),
            &identity_of(signer),
        )
    });
    check(signed, "Firma de membresía inválida", 403)?;
    let revision = match field(next, "revision") {
        JsValue::Number(revision) => *revision,
        _ => f64::NAN,
    };
    let expected = match previous.map(|previous| field(previous, "revision")) {
        Some(JsValue::Number(revision)) => revision + 1.0,
        _ => 0.0,
    };
    let parent = previous.map_or(JsValue::Null, |previous| {
        JsValue::String(digest(previous).as_str().into())
    });
    let chained = revision == expected && *field(next, "parent") == parent;
    check(chained, "Cadena de permisos inválida", 422)?;
    let Some(previous) = previous else {
        let owner = text_of(field(genesis, "owner"), "id");
        let first = issuer_id == owner
            && members.len() == 1
            && members
                .iter()
                .all(|m| member_id(m) == owner && role(m) == "owner");
        return Ok(check(first, "Membresía inicial inválida", 422)?);
    };
    if root {
        return Ok(());
    }
    let follows = time(previous, "created_at").is_some_and(|parent| instant >= parent);
    check(follows, "La política no puede preceder a su padre", 422)?;
    let manages = active(issuer, instant)
        && issuer.is_some_and(|m| role(m) == "owner" || truthy(m.get("invite")));
    check(manages, "El firmante no puede administrar miembros", 403)?;
    if issuer.is_some_and(|m| role(m) != "owner") {
        delegated(previous, next)?;
    }
    Ok(())
}

/// Delegated invitations add readers and maintainers, and never alter existing authority.
fn delegated(previous: &JsValue, next: &JsValue) -> Result<()> {
    let kept = |key: &str| digest(field(next, key)) == digest(field(previous, key));
    let message = "La delegación no permite modificar la recuperación";
    check(kept("recovery_keys"), message, 403)?;
    let message = "La delegación no permite autorizar aportes históricos";
    check(kept("history"), message, 403)?;
    for old in items(previous, "members") {
        let same = member(next, &member_id(old)).is_some_and(|new| digest(new) == digest(old));
        check(same, "La delegación sólo permite agregar miembros", 403)?;
    }
    for added in items(next, "members") {
        if member(previous, &member_id(added)).is_none() {
            let plain = role(added) != "owner"
                && !truthy(added.get("invite"))
                && !truthy(added.get("revoked"));
            check(plain, "No podés delegar ni conceder owner", 403)?;
        }
    }
    Ok(())
}
