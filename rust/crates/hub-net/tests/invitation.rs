use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hub_contracts::Secret;
use hub_js::{JsValue, KeyOrder, canonical};
use hub_net::{INVITATION_PREFIX, MAX_INVITATION_BYTES, decode_invitation, encode_invitation};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn packet() -> TestResult<JsValue> {
    Ok(hub_js::parse(
        r#"{"format":"agenthub-invitation-v1","member":{"expires_at":"2020-01-01T00:00:00.000Z"},"title":"Proyecto con espacios"}"#,
    )?)
}

#[test]
fn invitation_roundtrip_accepts_wrapped_paste_and_expired_content() -> TestResult {
    let packet = packet()?;
    let code = encode_invitation(&packet)?;
    assert_eq!(format!("{code:?}"), "Secret([redacted])");
    let wrapped = code
        .expose()
        .as_bytes()
        .chunks(37)
        .map(|chunk| std::str::from_utf8(chunk).map(str::to_owned))
        .collect::<Result<Vec<_>, _>>()?
        .join(" \n\u{200b}");
    let decoded = decode_invitation(&Secret::new(format!("  “{wrapped}”")))?;
    assert_eq!(
        canonical(&decoded, KeyOrder::CodeUnits),
        canonical(&packet, KeyOrder::CodeUnits)
    );
    Ok(())
}

#[test]
fn invitation_rejects_truncated_and_multiple_codes_without_echoing_them() -> TestResult {
    for pasted in ["ahinv1.AA".to_owned(), "ahinv1.AAAA ahinv1.BBBB".to_owned()] {
        let error = decode_invitation(&Secret::new(pasted.clone()))
            .expect_err("invalid invitation must fail");
        assert!(!error.to_string().contains(&pasted));
        assert!(matches!(
            error.code,
            "invitation_invalid" | "invitation_multiple"
        ));
    }
    Ok(())
}

#[test]
fn legacy_json_preserves_inner_spaces_and_ignores_outer_quotes() -> TestResult {
    let decoded = decode_invitation(&Secret::new(
        "  '  {\"title\":\"dos palabras\",\"format\":\"agenthub-invitation-v1\"} trailing",
    ))?;
    assert_eq!(
        canonical(&decoded, KeyOrder::CodeUnits),
        r#"{"format":"agenthub-invitation-v1","title":"dos palabras"}"#
    );
    Ok(())
}

#[test]
fn invitation_rejects_a_brotli_decompression_bomb() -> TestResult {
    let mut compressed = Vec::new();
    {
        let mut writer = brotli::CompressorWriter::new(&mut compressed, 4096, 0, 22);
        writer.write_all(&vec![b' '; MAX_INVITATION_BYTES + 1])?;
    }
    let code = Secret::new(format!(
        "{INVITATION_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(compressed)
    ));
    let error = match decode_invitation(&code) {
        Ok(_) => return Err(std::io::Error::other("decompression bomb was accepted").into()),
        Err(error) => error,
    };
    assert_eq!(error.status, 422);
    assert_eq!(error.code, "invitation_too_large");
    Ok(())
}

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_fixture() -> TestResult<Fixture> {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    if !repository.join("node_modules/esbuild").is_dir() {
        return Err(std::io::Error::other(format!(
            "faltan dependencias para interop 1.0.1; ejecutá `npm ci --prefix {}` antes de las pruebas",
            repository.display()
        ))
        .into());
    }
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    let output = std::env::temp_dir().join(format!(
        "agenthub-invitation-1.0.1-{}-{}",
        std::process::id(),
        BUILDS.fetch_add(1, Ordering::Relaxed)
    ));
    let status = Command::new("node")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/build-reference.mjs"))
        .arg(&repository)
        .arg(&output)
        .current_dir(&repository)
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other("no se pudo armar el fixture 1.0.1").into());
    }
    Ok(Fixture(output))
}

fn node_call(fixture: &Path, request: &JsValue) -> TestResult<JsValue> {
    let mut child = Command::new("node")
        .arg(fixture.join("node/invitation.mjs"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("Node invitation helper has no stdin"))?;
    stdin.write_all(hub_js::stringify(request).as_bytes())?;
    stdin.write_all(b"\n")?;
    drop(stdin);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(std::io::Error::other("Node invitation helper failed").into());
    }
    let text = std::str::from_utf8(&output.stdout)?;
    let response = hub_js::parse(text.trim())?;
    if !matches!(response.get("ok"), Some(JsValue::Bool(true))) {
        return Err(std::io::Error::other("Node invitation operation failed").into());
    }
    Ok(response)
}

fn object(entries: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn wrapped(value: &str) -> String {
    value
        .as_bytes()
        .chunks(41)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" \n\u{200b}")
}

#[test]
fn invitation_codes_interoperate_with_agent_hub_1_0_1_both_ways() -> TestResult {
    let fixture = build_fixture()?;
    let packet = hub_js::parse(
        r#"{"format":"agenthub-invitation-v1","title":"Rust → Node \ud800","member":{"expires_at":"2020-01-01T00:00:00.000Z"}}"#,
    )?;

    let rust_code = encode_invitation(&packet)?;
    let node_decoded = node_call(
        &fixture.0,
        &object(vec![
            ("cmd", JsValue::String("decode".into())),
            (
                "code",
                JsValue::String(wrapped(rust_code.expose()).as_str().into()),
            ),
        ]),
    )?;
    assert_eq!(
        canonical(
            node_decoded
                .get("value")
                .ok_or_else(|| std::io::Error::other("Node decode value missing"))?,
            KeyOrder::CodeUnits,
        ),
        canonical(&packet, KeyOrder::CodeUnits)
    );

    let node_encoded = node_call(
        &fixture.0,
        &object(vec![
            ("cmd", JsValue::String("encode".into())),
            ("value", packet.clone()),
        ]),
    )?;
    let code = node_encoded
        .get("value")
        .and_then(JsValue::as_str_units)
        .and_then(|value| value.to_utf8())
        .ok_or_else(|| std::io::Error::other("Node invitation code missing"))?;
    let rust_decoded = decode_invitation(&Secret::new(wrapped(&code)))?;
    assert_eq!(
        canonical(&rust_decoded, KeyOrder::CodeUnits),
        canonical(&packet, KeyOrder::CodeUnits)
    );
    Ok(())
}

/// The value or the refusal of each implementation for the same pasted text.
fn both_decode(fixture: &Path, pasted: &str) -> TestResult<(Option<String>, Option<String>)> {
    let request = object(vec![
        ("cmd", JsValue::String("decode".into())),
        ("code", JsValue::String(pasted.into())),
    ]);
    let node = node_call(fixture, &request)
        .ok()
        .and_then(|response| response.get("value").cloned())
        .map(|value| canonical(&value, KeyOrder::CodeUnits));
    let rust = decode_invitation(&Secret::new(pasted))
        .ok()
        .map(|value| canonical(&value, KeyOrder::CodeUnits));
    Ok((node, rust))
}

#[test]
fn text_around_a_code_decodes_as_in_1_0_x() -> TestResult {
    let fixture = build_fixture()?;
    let mut accepted = 0;
    for title in ["a", "ab", "abc", "abcd", "abcde"] {
        let packet = hub_js::parse(&format!(r#"{{"title":"{title}"}}"#))?;
        let code = encode_invitation(&packet)?;
        let code = code.expose();
        for suffix in [
            "",
            " Te paso el código",
            "x",
            "xy",
            "xyz",
            "wxyz",
            " .",
            "\u{feff}\u{85}fin",
        ] {
            let (node, rust) = both_decode(&fixture.0, &format!("{code}{suffix}"))?;
            assert_eq!(rust, node, "title {title}, suffix {suffix:?}");
            accepted += usize::from(node.is_some());
        }
        for cut in 1..6 {
            let (node, rust) = both_decode(&fixture.0, &code[..code.len() - cut])?;
            assert_eq!(rust, node, "title {title}, cut {cut}");
        }
    }
    assert!(accepted > 0);
    Ok(())
}
