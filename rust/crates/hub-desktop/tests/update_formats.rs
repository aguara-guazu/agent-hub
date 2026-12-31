//! The journal, the state and the manifest of the updater against the modules of 1.0.3.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::{Command, Stdio};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{Scratch, repository};
use ed25519_dalek::{Signer as _, SigningKey};
use hub_desktop::hub_stop::Reason;
use hub_desktop::stop_intent::{StopIntent, Strategy};
use hub_desktop::update::contract::{
    Artifact, Blacklisted, Healthy, Identity, Phase, Started, Transaction, TrustSet, blocked,
    parse_blacklist,
};
use hub_desktop::update::journal::{self, Journal, Patch, Recorded};
use hub_desktop::update::store::{Store, StoredIntent};
use hub_desktop::update::trust::{
    Bundled, Rejected, effective_trust, load_bundled, parse_trust_set, verify_manifest,
};
use hub_js::JsValue;
use serde_json::{Value, json};

fn reference(input: &Value) -> Value {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/update-reference.mjs");
    let mut child = Command::new("node")
        .arg(fixture)
        .env("REPOSITORY", repository())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.to_string().as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "the reference failed");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn parsed(raw: &str) -> JsValue {
    hub_js::parse(raw).unwrap()
}

fn outcome<T: Into<Value>>(result: Result<T, String>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value.into() }),
        Err(error) => json!({ "error": error }),
    }
}

const ID: &str = "lq3x9-0a1b2c3d";

fn journal_in(state: &str) -> Value {
    let digest = "a".repeat(64);
    json!({
        "schema": 1, "transaction_id": ID, "phase": "staged",
        "from": { "version": "1.0.3", "digest": digest },
        "to": { "version": "2.0.0", "digest": "b".repeat(64), "size": 90_000_000, "auth": "integrity_only" },
        "paths": {
            "installed": "/Applications/Agent Hub.app",
            "incoming": format!("/Applications/Agent Hub.app.incoming-{ID}"),
            "runtime_old": format!("{state}/runtime/versions/1.0.3/Agent Hub.app"),
        },
        "old_app": { "pid": 4321, "start": "Wed Dec 30 10:00:00 2026" },
        "new_app": null, "watchdog": null,
        "updated_at": "2026-12-30T13:00:00.000Z",
    })
}

/// `journal` with the value at `pointer` replaced, or the property removed.
fn changed(journal: &Value, pointer: &str, value: Option<Value>) -> String {
    let mut journal = journal.clone();
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    let parent = journal
        .pointer_mut(parent)
        .unwrap()
        .as_object_mut()
        .unwrap();
    match value {
        Some(value) => parent.insert(key.to_owned(), value),
        None => parent.shift_remove(key),
    };
    journal.to_string()
}

fn key(seed: u8) -> (SigningKey, String) {
    let signing = SigningKey::from_bytes(&[seed; 32]);
    let mut spki = vec![
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    spki.extend_from_slice(signing.verifying_key().as_bytes());
    (signing, STANDARD.encode(spki))
}

#[test]
fn keeps_the_contract_of_the_journal() {
    let base = journal_in("/state");
    let trust =
        json!({ "keys": [{ "id": "k1", "ed25519_spki_b64": "QUJD" }], "revoked": ["a", "a"] });
    let mut signed = base.clone();
    signed["to"]["auth"] = json!("publisher_authenticated");
    signed["next_trust"] = trust.clone();
    let mut journals = vec![
        base.to_string(),
        signed.to_string(),
        "null".to_owned(),
        "[]".to_owned(),
        "7".to_owned(),
    ];
    let edits: [(&str, Option<Value>); 34] = [
        ("/extra", Some(json!(1))),
        ("/schema", Some(json!(2))),
        ("/transaction_id", Some(json!("short"))),
        ("/transaction_id", Some(json!("with_underscore"))),
        ("/phase", Some(json!("other"))),
        ("/from", Some(json!([]))),
        ("/from/extra", Some(json!(1))),
        ("/to/extra", Some(json!(1))),
        ("/paths/extra", Some(json!(1))),
        ("/from/version", Some(json!("01.0.0"))),
        ("/from/version", Some(json!("1.0"))),
        ("/from/digest", Some(json!("A".repeat(64)))),
        ("/to/version", Some(json!("2.0.0-rc.1"))),
        ("/to/size", Some(json!(0))),
        ("/to/size", Some(json!(1.5))),
        ("/to/size", Some(json!("9"))),
        ("/to/auth", Some(json!("none"))),
        ("/paths/installed", Some(json!("Agent Hub.app"))),
        ("/paths/incoming", None),
        ("/updated_at", Some(json!("2026-12-30T13:00:00"))),
        ("/updated_at", Some(json!("2026-02-30T13:00:00Z"))),
        ("/updated_at", Some(json!("2026-13-01T13:00:00Z"))),
        ("/updated_at", Some(json!("2026-12-30T25:00:00Z"))),
        ("/next_trust", Some(trust)),
        ("/old_app", Some(json!({ "pid": 1, "start": "x" }))),
        ("/old_app", Some(json!({ "pid": 4.5, "start": "x" }))),
        ("/old_app", Some(json!({ "pid": 9, "start": "" }))),
        (
            "/old_app",
            Some(json!({ "pid": 9, "start": "x", "extra": 1 })),
        ),
        ("/old_app", Some(Value::Null)),
        ("/new_app", None),
        ("/new_app", Some(json!({ "pid": 9, "start": "x" }))),
        ("/watchdog", Some(json!({}))),
        ("/watchdog", Some(json!({ "pid": 9, "start": "x" }))),
        ("/from/version", Some(json!("0.15.6"))),
    ];
    journals.extend(
        edits
            .into_iter()
            .map(|(pointer, value)| changed(&base, pointer, value)),
    );
    for (pointer, value) in [
        ("/next_trust", json!(null)),
        ("/next_trust/keys", json!({})),
        ("/next_trust/keys/0", json!(1)),
        (
            "/next_trust/keys",
            json!([{ "id": "k 1", "ed25519_spki_b64": "QUJD" }]),
        ),
        (
            "/next_trust/keys",
            json!([{ "id": "k1", "ed25519_spki_b64": "QU JD" }]),
        ),
        (
            "/next_trust/keys",
            json!([{ "id": "k1", "ed25519_spki_b64": "QUJD", "x": 1 }]),
        ),
        (
            "/next_trust/keys",
            json!([{ "id": "k1", "ed25519_spki_b64": "QUJD" }, { "id": "k1", "ed25519_spki_b64": "QUJD" }]),
        ),
        ("/next_trust/revoked", json!([1])),
    ] {
        let mut journal = signed.clone();
        *journal.pointer_mut(pointer).unwrap() = value.clone();
        journals.push(journal.to_string());
    }
    let mut journal = signed.clone();
    journal["next_trust"]["extra"] = json!(1);
    journals.push(journal.to_string());

    let installed = "/Applications/Agent Hub.app";
    let layouts: Vec<Value> = [
        ("/paths/installed", installed.to_owned()),
        ("/paths/installed", format!("{installed}/")),
        ("/paths/installed", "/Applications//Agent Hub.app".to_owned()),
        ("/paths/installed", "/Applications/x/../Agent Hub.app".to_owned()),
        ("/paths/installed", "/Applications/Agent Hub".to_owned()),
        ("/paths/installed", "/Other/Agent Hub.app".to_owned()),
        ("/paths/incoming", format!("{installed}.incoming-other-id-123")),
        ("/paths/runtime_old", "/state/runtime/versions/1.0.2/Agent Hub.app".to_owned()),
    ]
    .into_iter()
    .map(|(pointer, value)| json!({ "raw": changed(&base, pointer, Some(json!(value))), "stateDir": "/state" }))
    .collect();

    let digest = "a".repeat(64);
    let lists: Vec<Option<String>> = vec![
        None,
        Some("[]".into()),
        Some("null".into()),
        Some("{}".into()),
        Some(r#"["1.2.3","2.0.0"]"#.into()),
        Some(r#"["01.2.3"]"#.into()),
        Some(r#"[{"version":"1.2.3","digest":null}]"#.into()),
        Some(format!(r#"[{{"digest":"{digest}","version":"1.2.3"}}]"#)),
        Some(r#"[{"version":"1.2.3"}]"#.into()),
        Some(r#"[{"version":"1.2.3","digest":"ab"}]"#.into()),
        Some(r#"[{"version":"1.2.3","digest":null,"x":1}]"#.into()),
        Some("[1]".into()),
    ];
    let entries = [
        json!([]),
        json!([{ "version": "1.2.3", "digest": null }]),
        json!([{ "version": "1.2.3", "digest": digest }]),
    ];
    let blocks: Vec<Value> = entries
        .iter()
        .flat_map(|entries| {
            ["1.2.3", "1.2.4"].map(|version| json!({ "entries": entries, "version": version }))
        })
        .collect();
    let markers = [
        json!({ "transaction_id": ID, "version": "2.0.0", "pid": 9, "start": "x" }),
        json!({ "transaction_id": ID, "version": "2.0.0", "at": "2026-12-30T13:00:00.5Z" }),
        json!({ "transaction_id": ID, "version": "2.0.0", "at": "2026-12-30T13:00:00.Z" }),
        json!({ "transaction_id": ID, "version": "2.0.0", "at": "2026-12-30 13:00:00Z" }),
        json!({ "transaction_id": "x", "version": "2.0.0", "pid": 9, "start": "x" }),
        json!({ "transaction_id": ID, "version": "2.0.0", "pid": 1, "start": "x" }),
        json!({ "transaction_id": ID, "version": "2.0.0", "pid": 9, "start": "x", "extra": 1 }),
    ]
    .map(|marker| marker.to_string());

    let expected = reference(
        &json!({ "mode": "contract", "journals": journals, "layouts": layouts,
        "lists": lists, "blocks": blocks, "markers": markers }),
    );

    let parse = |raw: &str| Transaction::parse(&parsed(raw));
    for (raw, expected) in journals
        .iter()
        .zip(expected["journals"].as_array().unwrap())
    {
        let found = outcome(parse(raw).map(|journal| hub_js::stringify(&journal.to_js())));
        assert_eq!(&found, expected, "{raw}");
    }
    for (raw, expected) in journals.iter().zip(expected["crosses"].as_array().unwrap()) {
        let found = outcome(parse(raw).map(|journal| journal.crosses_memory_upgrade()));
        assert_eq!(&found, expected, "{raw}");
    }
    for (layout, expected) in layouts.iter().zip(expected["layouts"].as_array().unwrap()) {
        let journal = parse(layout["raw"].as_str().unwrap()).unwrap();
        let found = outcome(journal.validate_layout("/state").map(|()| Value::Null));
        assert_eq!(&found, expected, "{layout}");
    }
    let advance: Vec<Vec<bool>> = Phase::ALL
        .iter()
        .map(|from| Phase::ALL.iter().map(|to| from.can_advance(*to)).collect())
        .collect();
    assert_eq!(json!(advance), expected["advance"]);
    assert_eq!(json!(Phase::ALL.map(Phase::rank)), expected["ranks"]);
    let list_of = |raw: Option<&str>| {
        let value = raw.map(parsed);
        parse_blacklist(value.as_ref()).map_or(Value::Null, |entries| {
            entries
                .iter()
                .map(|entry| entry.to_js().to_serde())
                .collect()
        })
    };
    for (raw, expected) in lists.iter().zip(expected["lists"].as_array().unwrap()) {
        assert_eq!(&list_of(raw.as_deref()), expected, "{raw:?}");
    }
    for (block, expected) in blocks.iter().zip(expected["blocks"].as_array().unwrap()) {
        let entries = parse_blacklist(Some(&parsed(&block["entries"].to_string()))).unwrap();
        let version = block["version"].as_str().unwrap();
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let found = [
            Artifact::Any,
            Artifact::Unresolved,
            Artifact::Digest(&a),
            Artifact::Digest(&b),
        ]
        .map(|artifact| blocked(&entries, version, artifact));
        assert_eq!(&json!(found), expected, "{block}");
    }
    for (raw, expected) in markers.iter().zip(expected["markers"].as_array().unwrap()) {
        let value = parsed(raw);
        let started = Started::parse(&value).map(|marker| marker.to_js().to_serde());
        let healthy = Healthy::parse(&value).map(|marker| marker.to_js().to_serde());
        assert_eq!(&json!([started, healthy]), expected, "{raw}");
    }
}

#[test]
fn trusts_as_the_reference() {
    let (first, first_spki) = key(1);
    let (second, second_spki) = key(2);
    let entry = |id: &str, spki: &str| json!({ "id": id, "ed25519_spki_b64": spki });
    let set = |keys: Value, revoked: Value| json!({ "keys": keys, "revoked": revoked });
    let one = |spki: &str| set(json!([entry("k1", spki)]), json!([]));
    let bytes = STANDARD.decode(&first_spki).unwrap();
    let with = |change: fn(&mut Vec<u8>)| {
        let mut bytes = bytes.clone();
        change(&mut bytes);
        STANDARD.encode(bytes)
    };
    let values = [
        one(&first_spki),
        set(
            json!([entry("k1", &first_spki), entry("k2", &second_spki)]),
            json!(["k1", "k1", "old"]),
        ),
        set(
            json!([entry("k1", &first_spki), entry("k1", &second_spki)]),
            json!([]),
        ),
        set(json!([entry("bad id", &first_spki)]), json!([])),
        set(json!([]), json!([])),
        set(json!([entry("k1", &first_spki)]), json!(["k1"])),
        set(json!([entry("k1", &first_spki)]), json!(["no valid"])),
        one(&with(|bytes| bytes.truncate(43))),
        one(&with(|bytes| bytes.push(0))),
        one(&with(|bytes| bytes[8] = 0x71)),
        one(&with(|bytes| bytes[12..].fill(0xff))),
        one(&format!(" {first_spki}\n")),
        one(&first_spki.replace('+', "-").replace('/', "_")),
        one(first_spki.trim_end_matches('=')),
        one("not base64"),
        set(
            json!([{ "id": "k1", "ed25519_spki_b64": first_spki, "x": 1 }]),
            json!([]),
        ),
        json!({ "keys": [], "revoked": [], "x": 1 }),
        json!({ "schema": 1, "keys": [], "revoked": [] }),
        json!({ "schema": 2, "keys": [], "revoked": [] }),
        json!({ "keys": {}, "revoked": [] }),
        Value::Null,
    ];
    let sets: Vec<Value> = values
        .iter()
        .flat_map(|value| {
            [(false, false), (true, false), (false, true)].map(|(require_active, schema)| {
                json!({ "raw": value.to_string(), "requireActive": require_active, "schema": schema })
            })
        })
        .collect();

    let digest = "c".repeat(64);
    let asset = |name: &str| format!(r#"{{"name":"{name}","sha256":"{digest}","size":30000000}}"#);
    let manifest = |assets: &[String], rest: &str| {
        format!(
            r#"{{"assets":[{}]{rest},"schema":1,"version":"2.0.0"}}"#,
            assets.join(",")
        )
    };
    let plain = manifest(
        &[
            asset("AgentHub-arm64.dmg"),
            asset("AgentHub-x86_64.AppImage"),
        ],
        "",
    );
    let rotation = format!(
        r#","next_trust":{{"keys":[{{"ed25519_spki_b64":"{second_spki}","id":"k2"}}],"revoked":["k1"]}}"#
    );
    let rotating = manifest(&[asset("a")], &rotation);
    let sign = |signing: &SigningKey, id: &str, raw: &str| {
        let signature = STANDARD.encode(signing.sign(raw.as_bytes()).to_bytes());
        json!({ "key_id": id, "sig_b64": signature }).to_string()
    };
    let trusted: Value = one(&first_spki);
    let empty = set(json!([]), json!([]));
    let revoked = set(json!([entry("k1", &first_spki)]), json!(["k1"]));
    let case = |raw: &str, signature: Option<String>, set: &Value, require: bool| json!({ "raw": raw, "signature": signature, "set": set, "require": require });
    let mut manifests = vec![
        case(&plain, None, &empty, false),
        case(&rotating, None, &empty, false),
        case(&plain, None, &empty, true),
        case(&plain, None, &trusted, false),
        case(&plain, Some(sign(&first, "k1", &plain)), &trusted, false),
        case(
            &rotating,
            Some(sign(&first, "k1", &rotating)),
            &trusted,
            true,
        ),
        case(&plain, Some(sign(&second, "k1", &plain)), &trusted, false),
        case(&plain, Some(sign(&first, "k9", &plain)), &trusted, false),
        case(&plain, Some(sign(&first, "k1", &plain)), &revoked, false),
        case(&plain, Some(sign(&first, "k1", &rotating)), &trusted, false),
        case(&plain, Some("{}".to_owned()), &trusted, false),
        case(&plain, Some("no json".to_owned()), &trusted, false),
        case(
            &plain,
            Some(r#"{"key_id":"k1","sig_b64":"AAAA"}"#.to_owned()),
            &trusted,
            false,
        ),
        case(
            &plain,
            Some(sign(&first, "k1", &plain).replace('}', r#","x":1}"#)),
            &trusted,
            false,
        ),
    ];
    for raw in [
        format!("{plain}\n"),
        format!("\u{feff}{plain}"),
        plain.replace("\"schema\":1", "\"schema\": 1"),
        plain.replace("30000000", "3e7"),
        plain.replace("30000000", "0"),
        plain.replace("2.0.0", "2.0"),
        plain.replace("\"schema\":1", "\"schema\":2"),
        manifest(&[asset("b"), asset("a")], ""),
        manifest(&[asset("a"), asset("a")], ""),
        manifest(&[asset("")], ""),
        manifest(&[asset("a")], r#","other":1"#),
        manifest(&[asset("a")], r#","next_trust":{"keys":[],"revoked":[]}"#),
        manifest(
            &[asset("\u{e9}"), asset("\u{1f600}"), asset("\u{ffff}")],
            "",
        ),
        manifest(&[], ""),
    ] {
        manifests.push(case(&raw, None, &empty, false));
    }

    let scratch = Scratch::new();
    let file = |name: &str, contents: &str| {
        let path = scratch.0.join(name);
        fs::write(&path, contents).unwrap();
        path
    };
    let bundled = [
        scratch.0.join("absent.json"),
        file(
            "good.json",
            &json!({ "schema": 1, "keys": [entry("k1", &first_spki)], "revoked": [] }).to_string(),
        ),
        file("shape.json", &one(&first_spki).to_string()),
        file("broken.json", "{"),
        scratch.0.clone(),
    ];
    let expected = reference(
        &json!({ "mode": "trust", "sets": sets, "manifests": manifests,
        "bundled": bundled }),
    );

    let to_value = |set: &TrustSet| set.to_js().to_serde();
    for (input, expected) in sets.iter().zip(expected["sets"].as_array().unwrap()) {
        let found = parse_trust_set(
            &parsed(input["raw"].as_str().unwrap()),
            input["requireActive"] == true,
            input["schema"] == true,
        );
        assert_eq!(
            &found.as_ref().map_or(Value::Null, to_value),
            expected,
            "{input}"
        );
    }
    for (input, expected) in manifests
        .iter()
        .zip(expected["manifests"].as_array().unwrap())
    {
        let trust = parse_trust_set(&parsed(&input["set"].to_string()), false, false).unwrap();
        let signature = input["signature"].as_str().map(str::as_bytes);
        let result = verify_manifest(
            input["raw"].as_str().unwrap().as_bytes(),
            signature,
            &trust,
            input["require"] == true,
        );
        let found = match result {
            Ok(verified) => {
                let manifest = verified.manifest;
                let assets: Vec<Value> = manifest
                    .assets
                    .iter()
                    .map(|a| json!({ "name": a.name, "size": a.size, "sha256": a.sha256 }))
                    .collect();
                let mut value =
                    json!({ "schema": 1, "version": manifest.version, "assets": assets });
                if let Some(next) = &manifest.next_trust {
                    value["next_trust"] = to_value(next);
                }
                json!({ "ok": [value, verified.trust.name(), verified.key_id] })
            }
            Err(Rejected::Manifest) => json!({ "error": "manifest" }),
            Err(Rejected::Signature) => json!({ "error": "signature" }),
        };
        assert_eq!(&found, expected, "{input}");
    }
    for (path, expected) in bundled.iter().zip(expected["bundled"].as_array().unwrap()) {
        let found = match load_bundled(path) {
            Bundled::Absent => json!({ "kind": "absent" }),
            Bundled::Found(set) => json!({ "kind": "ok", "trust": to_value(&set) }),
            Bundled::Invalid => json!({ "kind": "invalid" }),
        };
        assert_eq!(&found, expected, "{}", path.display());
    }
    let effective: Vec<Value> = sets
        .iter()
        .step_by(1)
        .filter_map(|input| parse_trust_set(&parsed(input["raw"].as_str().unwrap()), false, false))
        .flat_map(|set| {
            let other = TrustSet {
                keys: Vec::new(),
                revoked: vec!["old".into(), "shared".into()],
            };
            [
                effective_trust(Some(&set), None),
                effective_trust(Some(&other), Some(&set)),
                effective_trust(Some(&set), Some(&other)),
            ]
        })
        .map(|set| to_value(&set))
        .collect();
    assert_eq!(json!(effective), expected["effective"]);
}

/// The files of the folder as `snapshot` of the fixture gives them.
fn snapshot(folder: &Path) -> Vec<Value> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let path = folder.join(&name);
            let found = fs::metadata(&path).unwrap();
            if found.is_dir() {
                return json!([format!("{name}/"), snapshot(&path)]);
            }
            let mode = format!("{:o}", found.permissions().mode() & 0o777);
            json!([name, mode, fs::read_to_string(path).unwrap()])
        })
        .collect()
}

/// Replaces the times of writing, which differ between the two sides.
fn steady(value: &mut Value, state: &str) {
    match value {
        Value::String(text) => {
            let mut out = text.replace(state, "$STATE");
            let mark = "\"updated_at\":\"";
            if let Some(at) = out.find(mark) {
                let from = at + mark.len();
                let to = from + out[from..].find('"').unwrap();
                if !out[from..to].starts_with("2026-12-30T13:00:00") {
                    out.replace_range(from..to, "NOW");
                }
            }
            *text = out;
        }
        Value::Array(items) => items.iter_mut().for_each(|item| steady(item, state)),
        Value::Object(entries) => entries.iter_mut().for_each(|(key, item)| {
            if key == "updated_at" && item != "2026-12-30T13:00:00.000Z" {
                *item = json!("NOW");
            }
            steady(item, state);
        }),
        _ => {}
    }
}

fn loose_intent(value: &Value) -> StopIntent {
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    let mut intent = StopIntent::new(text("source_id").unwrap(), Reason::Update);
    if value["reason"] == "quit" {
        intent.reason = Reason::Quit;
    }
    intent.strategy = value["strategy"].as_str().map(|_| Strategy::Dmg);
    intent.transaction_id = text("transaction_id");
    intent.target_version = text("target_version");
    intent.stop_id = text("stop_id");
    intent.cooldown_until = text("cooldown_until");
    intent
}

/// One operation of the scenario over the Rust store.
fn operate(store: &Store, name: &str, args: &[Value]) -> Value {
    let text = |at: usize| args[at].as_str().unwrap().to_owned();
    let js = |value: &Value| parsed(&value.to_string());
    let done = |result: Result<(), hub_desktop::Error>| result.map(|()| Value::Null);
    let artifact =
        |value: &Value, run: &dyn Fn(Artifact<'_>) -> Result<bool, hub_desktop::Error>| match value
            .as_str()
        {
            Some("any") => run(Artifact::Any),
            Some(digest) => run(Artifact::Digest(digest)),
            None => run(Artifact::Unresolved),
        };
    let result: Result<Value, hub_desktop::Error> = match name {
        "read" => store.read().map(|state| {
            json!({ "maxInstalled": state.max_installed,
                "blacklist": state.blacklist.iter().map(|e| e.to_js().to_serde()).collect::<Vec<_>>(),
                "enabled": state.enabled, "requireSignature": state.require_signature,
                "trust": state.trust.map(|trust| trust.to_js().to_serde()) })
        }),
        "noteInstalled" => done(store.note_installed(&text(0))),
        "allows" => artifact(&args[2], &|found| store.allows(&text(0), &text(1), found))
            .map(Value::from),
        "enabled" => store
            .set_enabled(args[0] == true)
            .and_then(|()| store.is_enabled())
            .map(Value::from),
        "requireSignature" => done(store.require_signature()),
        "adopt" => done(store.adopt_trust(parse_trust_set(&js(&args[0]), false, false).unwrap())),
        "writeIntent" => done(store.write_stop_intent(&loose_intent(&args[0]))),
        "readIntent" => Ok(match store.read_stop_intent() {
            StoredIntent::Missing => json!({ "kind": "missing" }),
            StoredIntent::Corrupt => json!({ "kind": "corrupt" }),
            StoredIntent::Found(intent) => {
                json!({ "kind": "ok", "intent": intent.to_js().to_serde() })
            }
        }),
        "clearIntent" => done(store.clear_stop_intent()),
        "stage" => done(store.stage_transaction(&Transaction::parse(&js(&args[0])).unwrap())),
        "journal" => Ok(match journal::read_transaction(&store.dir) {
            Journal::Missing => json!({ "kind": "missing" }),
            Journal::Corrupt(reason) => json!({ "kind": "corrupt", "reason": reason }),
            Journal::Found(found) => json!({ "kind": "ok", "tx": found.to_js().to_serde() }),
        }),
        "advance" => {
            let identity = |value: &Value| {
                value.as_object().map(|identity| Identity {
                    pid: u32::try_from(identity["pid"].as_u64().unwrap()).unwrap(),
                    start: identity["start"].as_str().unwrap().to_owned(),
                })
            };
            let patch = Patch {
                new_app: args[2].get("new_app").map(identity),
                watchdog: args[2].get("watchdog").map(identity),
            };
            journal::advance_phase(&store.dir, &text(0), Phase::of(&text(1)).unwrap(), patch)
                .map(|written| Value::from(written.phase.name()))
                .map_err(hub_desktop::Error::Update)
        }
        "blacklist" => journal::add_to_blacklist(
            &store.dir,
            args[0]["version"].as_str().unwrap(),
            args[0]["digest"].as_str().unwrap(),
            &text(1),
        )
        .map(|recorded| match recorded {
            Recorded::State => json!("state"),
            Recorded::Sidecar => json!("sidecar"),
        })
        .map_err(Into::into),
        "merge" => journal::merge_sidecars(&store.dir)
            .map(|pending| {
                let pending: Vec<_> = pending.iter().map(|e: &Blacklisted| e.to_js().to_serde()).collect();
                json!({ "pending": pending })
            })
            .map_err(Into::into),
        "clear" => done(
            journal::clear_transaction_files(&store.dir, &text(0)).map_err(Into::into),
        ),
        "raw" => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(store.dir.join(text(0)))
                .unwrap();
            file.write_all(text(1).as_bytes()).unwrap();
            Ok(Value::Null)
        }
        "lock" => {
            let owner = Identity {
                pid: args[0]["pid"].as_u64().unwrap().try_into().unwrap(),
                start: args[0]["start"].as_str().unwrap().to_owned(),
            };
            let take = || journal::acquire_swap_lock(&store.dir, &owner).unwrap();
            let first = take();
            let second = take().is_some();
            let held = first.is_some();
            drop(first);
            Ok(json!([held, second, take().is_some()]))
        }
        "drop" => {
            fs::remove_file(store.dir.join(text(0))).unwrap();
            Ok(Value::Null)
        }
        "remnants" => Ok(json!(journal::has_incoming_remnants(&text(0)))),
        other => panic!("unknown operation {other}"),
    };
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(hub_desktop::Error::UpdateStateCorrupt) => json!({ "error": "corrupt-state" }),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

fn operations(state: &str) -> Vec<Value> {
    let (_, spki) = key(3);
    let digest = "b".repeat(64);
    let other = "d".repeat(64);
    let tx = journal_in(state);
    let mut wrong = tx.clone();
    wrong["paths"]["runtime_old"] = json!("/elsewhere/Agent Hub.app");
    let mut next = tx.clone();
    next["transaction_id"] = json!("another-0000");
    next["paths"]["incoming"] = json!("/Applications/Agent Hub.app.incoming-another-0000");
    let uuid = "0b9a3f6e-6f1d-4a53-9a1c-0d7d2f7a2b11";
    let intent = json!({ "schema": 1, "source_id": uuid, "reason": "update", "strategy": "dmg",
        "transaction_id": ID, "target_version": "2.0.0", "stop_id": "stop-1" });
    let app = json!({ "pid": 555, "start": "Wed Dec 30 10:00:00 2026" });
    let op = |name: &str, args: Value| {
        let mut op = vec![json!(name)];
        op.extend(args.as_array().unwrap().clone());
        Value::Array(op)
    };
    let advance = |phase: &str, patch: Value| op("advance", json!([ID, phase, patch]));
    let allows =
        |candidate: &str, artifact: Value| op("allows", json!([candidate, "1.0.3", artifact]));
    vec![
        op("read", json!([])),
        op("merge", json!([])),
        allows("2.0.0", json!("any")),
        allows("1.0.3", json!("any")),
        op("noteInstalled", json!(["1.5.0"])),
        op("noteInstalled", json!(["1.0.0"])),
        allows("1.5.0", json!("any")),
        allows("1.5.1", json!("any")),
        op("enabled", json!([false])),
        op("enabled", json!([true])),
        op("requireSignature", json!([])),
        op("requireSignature", json!([])),
        op(
            "adopt",
            json!([{ "keys": [{ "id": "k3", "ed25519_spki_b64": spki }], "revoked": ["k1"] }]),
        ),
        op("readIntent", json!([])),
        op("writeIntent", json!([intent])),
        op(
            "writeIntent",
            json!([{ "source_id": uuid, "reason": "update" }]),
        ),
        op("readIntent", json!([])),
        op("raw", json!(["stop-intent.json", "{\"schema\":1}"])),
        op("readIntent", json!([])),
        op("clearIntent", json!([])),
        op("journal", json!([])),
        op("stage", json!([wrong])),
        op("stage", json!([tx])),
        op("stage", json!([tx])),
        op("journal", json!([])),
        advance("swapped", json!({})),
        advance("watchdog_ready", json!({ "watchdog": app })),
        advance("watchdog_ready", json!({ "watchdog": null })),
        op("advance", json!(["another-0000", "swap_intent", {}])),
        advance("swap_intent", json!({})),
        op("stage", json!([next])),
        advance("swapped", json!({})),
        advance("launched", json!({ "new_app": app })),
        advance("admitting", json!({})),
        advance("admitted", json!({})),
        advance("swapped", json!({})),
        advance("healthy", json!({})),
        advance("done", json!({})),
        advance("ambiguous", json!({})),
        advance("done", json!({})),
        op("lock", json!([app])),
        op(
            "blacklist",
            json!([{ "version": "2.0.0", "digest": digest }, ID]),
        ),
        op(
            "blacklist",
            json!([{ "version": "2.0.0", "digest": digest }, ID]),
        ),
        allows("2.0.0", json!("any")),
        allows("2.0.0", Value::Null),
        allows("2.0.0", json!(digest)),
        allows("2.0.0", json!(other)),
        op(
            "raw",
            json!([
                "state.json",
                "{\"blacklist\":[1],\"maxInstalled\":\"1.5.0\"}"
            ]),
        ),
        op("read", json!([])),
        op("noteInstalled", json!(["9.0.0"])),
        op(
            "blacklist",
            json!([{ "version": "3.0.0", "digest": digest }, ID]),
        ),
        op("merge", json!([])),
        allows("3.0.0", json!("any")),
        op(
            "raw",
            json!([
                "state.json",
                "{\"kept\":true,\"maxInstalled\":\"1.5.0\",\"enabled\":true,\"requireSignature\":false,\"trust\":null}"
            ]),
        ),
        op("merge", json!([])),
        op("read", json!([])),
        allows("3.0.0", json!("any")),
        op("raw", json!(["state.json", "[]"])),
        op("read", json!([])),
        op("raw", json!(["transaction.json", "{\"schema\":1}"])),
        op("journal", json!([])),
        op("stage", json!([tx])),
        op("raw", json!([format!("started-{ID}.json"), "{}"])),
        op("raw", json!([format!("healthy-{ID}.json"), "{}"])),
        op("raw", json!([format!("watchdog-ready-{ID}.json"), "{}"])),
        op("raw", json!([format!("rollback-request-{ID}.json"), "{}"])),
        op("raw", json!([format!("rollback-ready-{ID}.json"), "{}"])),
        op("clear", json!([ID])),
        op("journal", json!([])),
        op("remnants", json!([format!("{state}/update/Hub.app")])),
        op("raw", json!(["Hub.app.incoming-abc", ""])),
        op("remnants", json!([format!("{state}/update/Hub.app")])),
        op("remnants", json!([format!("{state}/nowhere/Hub.app")])),
        // A state that is not there cannot take the entry: it waits beside it and blocks.
        op("drop", json!(["state.json"])),
        op(
            "blacklist",
            json!([{ "version": "3.0.0", "digest": digest }, ID]),
        ),
        allows("3.0.0", json!("any")),
        allows("3.1.0", json!("any")),
    ]
}

#[test]
fn keeps_the_state_as_the_reference() {
    let (ours, theirs) = (Scratch::new(), Scratch::new());
    let state = |scratch: &Scratch| scratch.0.to_str().unwrap().to_owned();
    let expected = reference(&json!({ "mode": "store", "stateDir": state(&theirs),
        "operations": operations(&state(&theirs)) }));
    let expected = expected.as_array().unwrap();
    let store = Store::new(&ours.0);
    let steps = operations(&state(&ours));
    assert_eq!(steps.len(), expected.len());
    for (number, (step, expected)) in steps.iter().zip(expected).enumerate() {
        let step = step.as_array().unwrap();
        let name = step[0].as_str().unwrap();
        let result = operate(&store, name, &step[1..]);
        let mut found = json!({ "result": result, "files": snapshot(&store.dir) });
        let mut expected = expected.clone();
        // How many were brought in is not used by anything.
        let merged = expected.pointer_mut("/result/ok");
        if let Some(merged) = merged.and_then(Value::as_object_mut)
            && merged.contains_key("pending")
        {
            merged.shift_remove("merged");
        }
        steady(&mut found, &state(&ours));
        steady(&mut expected, &state(&theirs));
        assert_eq!(found, expected, "step {number} {name}");
    }
    let mode = fs::metadata(&store.dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
}

#[test]
fn reads_the_state_that_started_nothing() {
    let scratch = Scratch::new();
    let store = Store::new(&scratch.0);
    assert!(!store.dir.exists());
    assert!(store.read().unwrap().enabled);
    assert!(!store.dir.exists());
}

/// 1.0.3 writes the state from its one thread; here the start and the console write it at once.
#[test]
fn keeps_the_changes_of_two_writers_of_the_state() {
    let scratch = Scratch::new();
    let store = Store::new(&scratch.0);
    let versions = store.clone();
    let writer = std::thread::spawn(move || {
        for patch in 1..=200 {
            versions.note_installed(&format!("1.0.{patch}")).unwrap();
        }
    });
    for turn in 0..200 {
        store.set_enabled(turn % 2 == 0).unwrap();
    }
    writer.join().unwrap();
    let state = store.read().unwrap();
    assert_eq!(state.max_installed, "1.0.200");
    assert!(!state.enabled);
}
