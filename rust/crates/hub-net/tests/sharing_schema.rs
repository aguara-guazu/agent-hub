use std::error::Error;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use std::sync::atomic::{AtomicU64, Ordering};

use hub_js::JsValue;
use hub_net::{validate_invitation, validate_policy};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
static FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

fn policy_text(extra: &str, members: &str) -> String {
    format!(
        r#"{{"project":"018f47f2-a662-7ba4-a43f-f4ac61844f4f","revision":0,"parent":null,"issuer":"{}","epoch":"018f47f2-a661-7b7d-a847-327e7928e912","created_at":"2026-12-29T20:00:00.000Z","members":[{}],"keys":{{"epoch":{{"enc":"enc","ciphertext":"cipher"}}}},"recovery_keys":{{}},"history":[],"supersedes":[],"signature":"proof"{extra}}}"#,
        "a".repeat(64),
        members,
    )
}

fn member() -> String {
    format!(
        r#"{{"identity":{{"id":"{}","signing":"sign","encryption":"enc","name":"Hub"}},"role":"owner","invite":true,"expires_at":null,"revoked":false}}"#,
        "a".repeat(64)
    )
}

#[test]
fn policy_schema_matches_real_text_entry() -> TestResult {
    let valid = hub_js::parse(&policy_text("", &member()))?;
    validate_policy(&valid)?;

    let extra = hub_js::parse(&policy_text(",\"extra\":true", &member()))?;
    assert!(validate_policy(&extra).is_err());

    let empty = hub_js::parse(&policy_text("", ""))?;
    assert!(validate_policy(&empty).is_err());

    let bad_role_text = member().replace("\"owner\"", "\"admin\"");
    let bad_role = hub_js::parse(&policy_text("", &bad_role_text))?;
    assert!(validate_policy(&bad_role).is_err());
    Ok(())
}

#[test]
fn policy_input_with_lone_surrogate_name_is_not_rejected() -> TestResult {
    let member = member().replace("\"Hub\"", "\"Hub \\ud800\"");
    let policy: JsValue = hub_js::parse(&policy_text("", &member))?;
    validate_policy(&policy)?;
    Ok(())
}

fn node_policy_results(texts: &[String]) -> TestResult<Vec<bool>> {
    let repository = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    if !repository.join("node_modules/esbuild").is_dir() {
        return Err(std::io::Error::other(format!(
            "faltan dependencias para paridad 1.0.1; ejecutá `npm ci --prefix {}`",
            repository.display()
        ))
        .into());
    }
    let output = std::env::temp_dir().join(format!(
        "agenthub-policy-1.0.1-{}-{}",
        std::process::id(),
        FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let status = Command::new("node")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/build-reference.mjs"))
        .arg(&repository)
        .arg(&output)
        .current_dir(&repository)
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other("no se pudo armar schema 1.0.1").into());
    }
    let mut child = Command::new("node")
        .arg(output.join("node/schema.mjs"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("schema helper without stdin"))?;
    for text in texts {
        stdin.write_all(text.as_bytes())?;
        stdin.write_all(b"\n")?;
    }
    drop(stdin);
    let result = child.wait_with_output()?;
    let _ = std::fs::remove_dir_all(output);
    if !result.status.success() {
        return Err(std::io::Error::other("schema helper failed").into());
    }
    std::str::from_utf8(&result.stdout)?
        .lines()
        .map(|line| {
            let value = hub_js::parse(line)?;
            Ok(matches!(value.get("ok"), Some(JsValue::Bool(true))))
        })
        .collect()
}

#[test]
fn policy_acceptance_matches_agent_hub_1_0_1() -> TestResult {
    let cases = vec![
        policy_text("", &member()),
        policy_text(",\"extra\":true", &member()),
        policy_text("", ""),
        policy_text("", &member().replace("\"owner\"", "\"admin\"")),
        policy_text("", &member().replace("\"Hub\"", "\"Hub \\ud800\"")),
    ];
    let node = node_policy_results(&cases)?;
    let rust = cases
        .iter()
        .map(|text| hub_js::parse(text).map(|value| validate_policy(&value).is_ok()))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rust, node);
    Ok(())
}

fn invitation_text(format: &str, proofs: bool) -> String {
    let identity = format!(
        r#"{{"id":"{}","signing":"sign","encryption":"enc","name":"Hub"}}"#,
        "a".repeat(64)
    );
    let proofs = if proofs {
        format!(r#", "proofs":[{}]"#, policy_text("", &member()))
    } else {
        String::new()
    };
    format!(
        r#"{{"format":"{format}","genesis":{{"id":"018f47f2-a662-7ba4-a43f-f4ac61844f4f","title":"Proyecto","description":"","recovery":{identity},"owner":{identity},"created_at":"2026-12-29T20:00:00.000Z","signature":"proof"}},"policies":[{}]{proofs}}}"#,
        policy_text("", &member())
    )
}

#[test]
fn invitation_schema_matches_agent_hub_1_0_1_from_text() -> TestResult {
    let cases = [
        invitation_text("agenthub-invitation-v1", false),
        invitation_text("agenthub-invitation-v1", true),
        invitation_text("agenthub-invitation-v2", false),
        invitation_text("agenthub-invitation-v1", false)
            .replace("\"policies\":[", "\"policies\":[],\"unused\":["),
    ];
    let requests = cases
        .iter()
        .map(|text| format!(r#"{{"schema":"invitation","value":{text}}}"#))
        .collect::<Vec<_>>();
    let node = node_policy_results(&requests)?;
    let rust = cases
        .iter()
        .map(|text| hub_js::parse(text).map(|value| validate_invitation(&value).is_ok()))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(rust, node);
    Ok(())
}
