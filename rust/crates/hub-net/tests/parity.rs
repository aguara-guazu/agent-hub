use std::error::Error;
use std::io;

use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsValue, stringify};
use hub_net::{
    BoxValue, Envelope, FrameDecoder, JoinTranscript, MAX_FRAME, channel_topic, code_key, decrypt,
    encrypt, identity, join_proof_v1, join_proof_v2, rendezvous_topic, same_proof, sign, unseal,
    validate_identity, verify,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn fixture() -> TestResult<JsValue> {
    Ok(hub_js::parse(include_str!("fixtures/crypto-1.0.1.json"))?)
}

fn field<'a>(value: &'a JsValue, key: &str) -> TestResult<&'a JsValue> {
    value
        .get(key)
        .ok_or_else(|| io::Error::other(format!("fixture field missing: {key}")).into())
}

fn text(value: &JsValue) -> TestResult<String> {
    value
        .as_str_units()
        .and_then(|value| value.to_utf8())
        .ok_or_else(|| io::Error::other("fixture value is not a UTF-8 string").into())
}

fn public_identity(value: &JsValue) -> TestResult<InterhubPeerIdentity> {
    Ok(InterhubPeerIdentity {
        id: text(field(value, "id")?)?,
        signing: text(field(value, "signing")?)?,
        encryption: text(field(value, "encryption")?)?,
        name: text(field(value, "name")?)?,
    })
}

#[test]
fn identity_and_signature_match_agent_hub_1_0_1() -> TestResult {
    let fixture = fixture()?;
    let expected = public_identity(field(&fixture, "identity")?)?;
    let identity = identity(Some(Secret::new(text(field(&fixture, "seed")?)?)), "Vector")?;

    assert_eq!(identity.public(), &expected);
    let body = field(&fixture, "body")?;
    let signature = sign(body, &identity)?;
    assert_eq!(signature, text(field(&fixture, "signature")?)?);
    assert!(verify(body, &signature, &expected));
    Ok(())
}

#[test]
fn an_altered_identity_is_refused_as_in_agent_hub_1_0_3() -> TestResult {
    let fixture = fixture()?;
    let mut altered = public_identity(field(&fixture, "identity")?)?;
    altered.id = "0".repeat(64);
    let refused = validate_identity(&altered).err();
    assert_eq!(
        refused.map(|error| (error.status, error.message)),
        Some((422, "Identidad alterada".to_owned())),
    );
    Ok(())
}

#[test]
fn rust_unseals_agent_hub_1_0_1_hpke_envelope() -> TestResult {
    let fixture = fixture()?;
    let identity = identity(Some(Secret::new(text(field(&fixture, "seed")?)?)), "Vector")?;
    let raw = field(&fixture, "envelope")?;
    let envelope = Envelope {
        enc: text(field(raw, "enc")?)?,
        ciphertext: text(field(raw, "ciphertext")?)?,
    };

    let opened = unseal(&envelope, &identity, "vector")?;
    assert_eq!(
        hub_net::digest(&opened),
        hub_net::digest(field(&fixture, "value")?),
    );
    assert!(unseal(&envelope, &identity, "another-purpose").is_err());
    Ok(())
}

#[test]
fn aes_box_binds_ciphertext_to_its_purpose() -> TestResult {
    let key = Secret::new("CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk");
    let value = hub_js::parse(r#"{"nested":{"z":3,"a":1},"text":"á"}"#)?;
    let encrypted = encrypt(&value, &key, "shared-event")?;

    let decrypted = decrypt(&encrypted, &key, "shared-event")?;
    assert_eq!(hub_net::digest(&decrypted), hub_net::digest(&value));
    assert!(decrypt(&encrypted, &key, "interhub-event").is_err());

    let malformed = BoxValue {
        nonce: encrypted.nonce,
        ciphertext: encrypted.ciphertext,
        tag: "not-base64!".to_owned(),
    };
    assert!(decrypt(&malformed, &key, "shared-event").is_err());
    Ok(())
}

fn transcript() -> JoinTranscript {
    JoinTranscript {
        request: "018f47f2-a661-7b7d-a847-327e7928e912".to_owned(),
        nonce: "018f47f2-a662-7ba4-a43f-f4ac61844f4f".to_owned(),
        joiner: "a".repeat(64),
        creator: "b".repeat(64),
        joiner_noise: "c".repeat(64),
        creator_noise: "d".repeat(64),
    }
}

#[test]
fn join_topics_and_proofs_match_agent_hub_1_0_1_domains() -> TestResult {
    let code = Secret::new("correct horse battery staple");
    let key = code_key(&code);
    let roster = hub_js::parse(&format!(
        r#"{{"version":1,"members":[{{"hub_id":"{}"}}]}}"#,
        "a".repeat(64)
    ))?;
    let project = hub_js::parse(r#"{"format":"agenthub-invitation-v1","title":"Proyecto"}"#)?;

    assert_eq!(
        rendezvous_topic(&code),
        "fe975060cf0487139071f1866b81e54ff9b913556990e58c10cece84effc3974"
    );
    assert_eq!(
        key.expose(),
        "17506ccef9eaf2cd066490bac92863d6dca9f205d2df3b70da8af205790bd645"
    );
    assert_eq!(
        channel_topic("018f47f2-a661-7b7d-a847-327e7928e912"),
        "50a0dc9aa7f40cb9fb4deff85e252420f841cf280efa4a4b98c4c17d53aeb0be"
    );

    let join = join_proof_v1(&key, "join", &transcript(), None)?;
    let accept = join_proof_v1(&key, "accept", &transcript(), Some(&roster))?;
    let join2 = join_proof_v2(&key, "join2", &transcript(), None, None)?;
    let accept2 = join_proof_v2(
        &key,
        "accept2",
        &transcript(),
        Some(&roster),
        Some(&project),
    )?;

    assert_eq!(
        join,
        "9b58a46f596d11a9852cbb2d668f4614f9dc4c6cd63e33ab5c85bef8d881a654"
    );
    assert_eq!(
        accept,
        "911a15a288ce2a4e384e6b69663c87836bcb4e9db175ffe44d3fc20d1100d5b8"
    );
    assert_eq!(
        join2,
        "4b438d924b88564e6cef774e9135987bb907cdddf6ae8ad0ddb22d9fa83c7c21"
    );
    assert_eq!(
        accept2,
        "83de27f1e8ac45e3fd59c4bd7aa85ae695ea361fdf70f0c0a2f770bd1c2fac78"
    );
    assert!(same_proof(&join, &join));
    assert!(!same_proof(&join, &accept));
    assert!(!same_proof("00", "0000"));
    assert!(!same_proof("not-hex", "not-hex"));
    Ok(())
}

#[test]
fn frame_decoder_preserves_lone_surrogates_across_chunks() -> TestResult {
    let mut decoder = FrameDecoder::default();
    let first = decoder.push(br#"{"value":"\ud800"}"#)?;
    assert!(first.is_empty());
    let frames = decoder.push(b"\n")?;

    assert_eq!(frames.len(), 1);
    assert_eq!(stringify(&frames[0]), r#"{"value":"\ud800"}"#);
    Ok(())
}

#[test]
fn frame_decoder_reports_payload_bytes_for_protocol_limits() -> TestResult {
    let mut decoder = FrameDecoder::default();
    let wire = b"{\"type\":\"ih_pull\"}\n";
    let frames = decoder.push_sized(wire)?;

    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].bytes, wire.len() - 1);
    assert_eq!(stringify(&frames[0].value), r#"{"type":"ih_pull"}"#);
    Ok(())
}

#[test]
fn frame_decoder_rejects_more_than_max_frame_without_a_delimiter() -> TestResult {
    let mut decoder = FrameDecoder::default();
    let result = decoder.push(&vec![b'x'; MAX_FRAME + 1]);
    let Err(error) = result else {
        return Err(io::Error::other("oversized frame was accepted").into());
    };

    assert_eq!(error.status, 413);
    assert_eq!(error.code, "frame_too_large");
    Ok(())
}
