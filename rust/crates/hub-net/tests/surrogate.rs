//! Lone UTF-16 surrogates in data written by 1.0.1: never a reason to reject it, hashed and signed as
//! received, and unchanged when forwarded.

use std::error::Error;
use std::path::PathBuf;
use std::process::Command;

use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::JsValue;
use hub_net::{
    BoxValue, EventContext, FrameDecoder, decrypt, digest, encode_frame, open_shared_event,
    validate_policy, verify,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn fixture() -> TestResult<JsValue> {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let output =
        std::env::temp_dir().join(format!("agenthub-surrogate-1.0.1-{}", std::process::id()));
    let status = Command::new("node")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/build-reference.mjs"))
        .arg(&repository)
        .arg(&output)
        .current_dir(&repository)
        .status()?;
    if !status.success() {
        return Err("no se pudo armar el código de 1.0.1".into());
    }
    let result = Command::new("node")
        .arg(output.join("node/surrogate.mjs"))
        .output()?;
    let _ = std::fs::remove_dir_all(output);
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).into_owned().into());
    }
    Ok(hub_js::parse(std::str::from_utf8(&result.stdout)?)?)
}

fn text(value: &JsValue, key: &str) -> TestResult<String> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .and_then(|units| units.to_utf8())
        .ok_or_else(|| format!("falta {key}").into())
}

fn without(value: &JsValue, names: &[&str]) -> JsValue {
    let JsValue::Object(entries) = value else {
        return value.clone();
    };
    JsValue::Object(
        entries
            .iter()
            .filter(|(key, _)| {
                !names
                    .iter()
                    .any(|name| key.to_utf8().as_deref() == Some(*name))
            })
            .cloned()
            .collect(),
    )
}

fn forwarded(value: &JsValue) -> TestResult<JsValue> {
    let mut frames = FrameDecoder::default().push(&encode_frame(value)?)?;
    frames.pop().ok_or_else(|| "sin trama".into())
}

#[test]
fn lone_surrogates_from_1_0_1_verify_and_travel_unchanged() -> TestResult {
    let data = fixture()?;
    // The name holds the surrogate and takes no part in the signature check.
    let author = hub_js::parse(&text(&data, "author")?)?;
    let signer = InterhubPeerIdentity {
        id: text(&author, "id")?,
        signing: text(&author, "signing")?,
        encryption: text(&author, "encryption")?,
        name: "Hub".into(),
    };

    // The signed policy carries the surrogate in clear text.
    let written = text(&data, "policy")?;
    assert!(written.contains("\\ud800"));
    let policy = hub_js::parse(&written)?;
    validate_policy(&policy)?;
    let unsigned = without(&policy, &["signature"]);
    assert_eq!(digest(&unsigned), text(&data, "policy_digest")?);
    let member = policy
        .get("members")
        .and_then(|members| match members {
            JsValue::Array(items) => items.first(),
            _ => None,
        })
        .and_then(|member| member.get("identity"))
        .ok_or("falta el miembro")?;
    assert!(hub_js::stringify(member).contains("\\ud800"));
    assert!(verify(&unsigned, &text(&policy, "signature")?, &signer));
    assert_eq!(hub_js::stringify(&forwarded(&policy)?), written);

    // The event payload carries it encrypted, in the canonical key order it was sent with.
    let event = hub_js::parse(&text(&data, "event")?)?;
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-29T20:00:01.000Z")?.timestamp_millis();
    let key = Secret::new(text(&data, "key")?);
    let context = EventContext {
        policy: Some(&policy),
        current: &policy,
        current_hash: "policy",
        recovery_id: "",
        key: Some(&key),
        archive: None,
    };
    let opened = open_shared_event(&event, text(&data, "event")?.len(), &context, now)?;
    assert_eq!(hub_js::stringify(&opened.payload), text(&data, "stored")?);
    let body = event.get("body").ok_or("falta body")?;
    let header = hub_js::parse(&text(&data, "header")?)?;
    let payload = decrypt(
        &BoxValue {
            nonce: text(body, "nonce")?,
            ciphertext: text(body, "ciphertext")?,
            tag: text(body, "tag")?,
        },
        &key,
        &format!("event:{}", digest(&header)),
    )?;
    let expected = text(&data, "payload")?;
    assert!(expected.contains("\\ud83d") && expected.contains("\\udc00"));
    assert_eq!(hub_js::stringify(&payload), expected);
    assert_eq!(digest(&payload), text(&data, "payload_digest")?);
    assert_eq!(hub_js::stringify(&forwarded(&payload)?), expected);
    Ok(())
}
