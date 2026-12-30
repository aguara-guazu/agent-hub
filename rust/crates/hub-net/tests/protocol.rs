use std::error::Error;
use std::io;

use hub_contracts::Secret;
use hub_js::{JsValue, stringify};
use hub_net::{
    MAX_ENVELOPE_BYTES, digest, hello_at, identity, sign, verify_envelope_at, verify_hello_at,
    verify_shared_event_at,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const NOW_MS: i64 = 1_798_574_400_000;
const NOW: &str = "2026-12-29T20:00:00.000Z";

fn object(entries: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn string(value: &str) -> JsValue {
    JsValue::String(value.into())
}

fn test_identity() -> TestResult<hub_net::Identity> {
    Ok(identity(
        Some(Secret::new("CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk")),
        "Vector",
    )?)
}

#[test]
fn signed_hello_is_bound_to_noise_key_and_clock_window() -> TestResult {
    let identity = test_identity()?;
    let noise = [0x11; 32];
    let hello = hello_at(&identity, &noise, &[], NOW)?;

    let authenticated = verify_hello_at(&hello, &noise, NOW_MS)?;
    assert_eq!(authenticated.identity, identity.public().clone());
    assert!(authenticated.projects.is_empty());

    let wrong_noise = verify_hello_at(&hello, &[0x22; 32], NOW_MS);
    assert_eq!(wrong_noise.err().map(|error| error.status), Some(403));
    let expired = verify_hello_at(&hello, &noise, NOW_MS + 300_000);
    assert_eq!(expired.err().map(|error| error.status), Some(403));
    Ok(())
}

#[test]
fn hello_shape_is_checked_before_signature() -> TestResult {
    let identity = test_identity()?;
    let noise = [0x11; 32];
    let hello = hello_at(&identity, &noise, &[], NOW)?;
    let JsValue::Object(mut entries) = hello else {
        return Err(io::Error::other("hello is not an object").into());
    };
    entries.push(("extra".into(), JsValue::Bool(true)));

    let error = verify_hello_at(&JsValue::Object(entries), &noise, NOW_MS)
        .err()
        .ok_or_else(|| io::Error::other("hello with extra field was accepted"))?;
    assert_eq!(error.status, 422);
    assert_eq!(error.code, "hello_invalid");
    Ok(())
}

fn signed_envelope() -> TestResult<(JsValue, hub_net::Identity)> {
    let identity = test_identity()?;
    let unsigned = object(vec![
        ("version", JsValue::Number(1.0)),
        ("id", string("018f47f2-a661-7b7d-a847-327e7928e912")),
        ("channel_id", string("018f47f2-a662-7ba4-a43f-f4ac61844f4f")),
        ("origin_seq", JsValue::Number(7.0)),
        ("origin_hub_id", string(&identity.public().id)),
        ("origin_peer_public_key", string(&identity.public().signing)),
        ("origin_agent_id", JsValue::Null),
        ("kind", string("message")),
        ("occurred_at", string(NOW)),
        (
            "payload",
            object(vec![("type", string("message")), ("text", string("hola"))]),
        ),
    ]);
    let proof = sign(&unsigned, &identity)?;
    let JsValue::Object(mut entries) = unsigned else {
        return Err(io::Error::other("unsigned envelope is not an object").into());
    };
    entries.push(("signature".into(), string(&proof)));
    Ok((JsValue::Object(entries), identity))
}

#[test]
fn envelope_validation_runs_size_shape_then_original_value_signature() -> TestResult {
    let (envelope, identity) = signed_envelope()?;
    let bytes = stringify(&envelope).len();
    let verified = verify_envelope_at(&envelope, bytes, identity.public(), NOW_MS)?;
    assert_eq!(verified.id, "018f47f2-a661-7b7d-a847-327e7928e912");
    assert_eq!(verified.channel_id, "018f47f2-a662-7ba4-a43f-f4ac61844f4f");
    assert_eq!(verified.origin_seq, Some(7));
    assert_eq!(verified.value, envelope);

    let size_error = verify_envelope_at(
        &JsValue::Null,
        MAX_ENVELOPE_BYTES + 1,
        identity.public(),
        NOW_MS,
    )
    .err()
    .ok_or_else(|| io::Error::other("oversized envelope was accepted"))?;
    assert_eq!(size_error.status, 413);
    assert_eq!(size_error.code, "envelope_too_large");

    let shape_error = verify_envelope_at(&JsValue::Null, 4, identity.public(), NOW_MS)
        .err()
        .ok_or_else(|| io::Error::other("malformed envelope was accepted"))?;
    assert_eq!(shape_error.status, 422);
    assert_eq!(shape_error.code, "envelope_invalid");

    let JsValue::Object(mut tampered) = envelope else {
        return Err(io::Error::other("signed envelope is not an object").into());
    };
    for (key, value) in &mut tampered {
        if key.to_utf8().as_deref() == Some("payload") {
            *value = object(vec![
                ("type", string("message")),
                ("text", string("cambiado")),
            ]);
        }
    }
    let tampered = JsValue::Object(tampered);
    let signature_error = verify_envelope_at(
        &tampered,
        stringify(&tampered).len(),
        identity.public(),
        NOW_MS,
    )
    .err()
    .ok_or_else(|| io::Error::other("tampered envelope was accepted"))?;
    assert_eq!(signature_error.status, 403);
    assert_eq!(signature_error.code, "signature_invalid");
    Ok(())
}

#[test]
fn shared_event_schema_digest_and_signature_match_original_value() -> TestResult {
    let identity = test_identity()?;
    let unsigned = object(vec![
        ("project", string("018f47f2-a662-7ba4-a43f-f4ac61844f4f")),
        ("policy", string("policy-hash")),
        ("author", string(&identity.public().id)),
        ("created_at", string(NOW)),
        ("nonce", string("018f47f2-a661-7b7d-a847-327e7928e912")),
        (
            "body",
            object(vec![
                ("nonce", string("AAAAAAAAAAAAAAAA")),
                ("ciphertext", string("ciphertext")),
                ("tag", string("AAAAAAAAAAAAAAAAAAAAAA")),
            ]),
        ),
    ]);
    let event_id = digest(&unsigned);
    let proof = sign(&unsigned, &identity)?;
    let JsValue::Object(mut fields) = unsigned else {
        return Err(std::io::Error::other("shared event is not an object").into());
    };
    fields.push(("id".into(), string(&event_id)));
    fields.push(("signature".into(), string(&proof)));
    let event = JsValue::Object(fields);

    let verified =
        verify_shared_event_at(&event, stringify(&event).len(), identity.public(), NOW_MS)?;
    assert_eq!(verified.id, event_id);
    assert_eq!(verified.project, "018f47f2-a662-7ba4-a43f-f4ac61844f4f");

    let JsValue::Object(mut tampered) = event else {
        return Err(std::io::Error::other("verified event is not an object").into());
    };
    for (key, value) in &mut tampered {
        if key.to_utf8().as_deref() == Some("policy") {
            *value = string("changed");
        }
    }
    let tampered = JsValue::Object(tampered);
    assert!(
        verify_shared_event_at(
            &tampered,
            stringify(&tampered).len(),
            identity.public(),
            NOW_MS,
        )
        .is_err()
    );
    Ok(())
}
