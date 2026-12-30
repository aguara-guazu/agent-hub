//! The `.ahb` format over synthetic archives signed with a synthetic key.
//!
//! With `HUB_STORE_AHB_DIR` set, the rejected archives stay there with the expected codes, to be
//! checked by the reference implementation.

#![allow(clippy::unwrap_used, clippy::panic)]

use hub_js::{JsString, JsValue};
use hub_store::Secret;
use hub_store::backup_key::BackupAuthKey;
use hub_store::snapshot::*;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const ID: &str = "11111111-1111-4111-8111-111111111111";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("hub-ahb-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn key() -> BackupAuthKey {
    BackupAuthKey {
        key: Secret::new([7; 32]),
        generation: "env".to_owned(),
    }
}

fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

fn number(value: u64) -> JsValue {
    JsValue::Number(value as f64)
}

fn object(fields: Vec<(&str, JsValue)>) -> JsValue {
    JsValue::Object(
        fields
            .into_iter()
            .map(|(k, v)| (JsString::from(k), v))
            .collect(),
    )
}

fn set(value: &mut JsValue, name: &str, next: JsValue) {
    let JsValue::Object(fields) = value else {
        panic!("not an object");
    };
    let name = JsString::from(name);
    match fields.iter_mut().find(|(k, _)| *k == name) {
        Some(field) => field.1 = next,
        None => fields.push((name, next)),
    }
}

fn at<'a>(value: &'a mut JsValue, path: &[&str]) -> &'a mut JsValue {
    path.iter().fold(value, |value, step| match value {
        JsValue::Object(fields) => {
            let name = JsString::from(*step);
            &mut fields.iter_mut().find(|(k, _)| *k == name).unwrap().1
        }
        JsValue::Array(items) => &mut items[step.parse::<usize>().unwrap()],
        _ => panic!("not a container"),
    })
}

/// A payload with the three databases and one original, and its signed manifest.
fn build(scratch: &Scratch) -> (PathBuf, JsValue) {
    let payload_path = scratch.0.join("payload.bin");
    let mut payload = File::create(&payload_path).unwrap();
    let names = [
        ("databases/memory.sqlite", EntryKind::Database),
        ("databases/hub.db", EntryKind::Database),
        ("databases/decisions.sqlite", EntryKind::Database),
        ("originals/ab/note.txt", EntryKind::Original),
    ];
    let mut entries = Vec::new();
    let mut offset = 0;
    for (index, (name, kind)) in names.into_iter().enumerate() {
        let source = scratch.0.join(format!("source-{index}"));
        fs::write(&source, format!("synthetic {name}\n").repeat(5_000)).unwrap();
        let entry = write_entry(&mut payload, name, kind, offset, &source).unwrap();
        offset += entry.length;
        entries.push(entry);
    }
    let databases = entries
        .iter()
        .zip(SNAPSHOT_DATABASES)
        .map(|(entry, name)| {
            object(vec![
                ("name", text(name)),
                ("entry", text(&entry.name)),
                ("sha256", text(&entry.sha256)),
                ("raw_sha256", text(&entry.raw_sha256)),
                ("counts", object(vec![])),
            ])
        })
        .collect();
    let listed = entries
        .iter()
        .map(|entry| {
            object(vec![
                ("name", text(&entry.name)),
                ("kind", text(entry.kind.name())),
                ("offset", number(entry.offset.unwrap())),
                ("length", number(entry.length)),
                ("sha256", text(&entry.sha256)),
                ("raw_sha256", text(&entry.raw_sha256)),
                ("raw_bytes", number(entry.raw_bytes)),
            ])
        })
        .collect();
    let manifest = object(vec![
        ("format", text(FORMAT)),
        ("version", number(1)),
        ("id", text(ID)),
        ("generation", text("22222222-2222-4222-8222-222222222222")),
        ("created_at", text("2026-12-29T12:00:00.000Z")),
        ("app_version", text("1.0.1")),
        ("sqlite_version", text("3.54.0")),
        ("compression", text("zstd")),
        ("directories", JsValue::Array(vec![text("originals")])),
        ("entries", JsValue::Array(listed)),
        ("databases", JsValue::Array(databases)),
        (
            "counts",
            object(vec![("Zeta", number(1)), ("alfa", number(2))]),
        ),
        ("total_bytes", number(offset)),
        ("total_uncompressed", number(4)),
        (
            "signing_key",
            object(vec![("source", text("env")), ("id", text("env"))]),
        ),
    ]);
    (payload_path, manifest)
}

fn signed(mut manifest: JsValue) -> JsValue {
    let value = sign(&manifest, &key().key).unwrap();
    let auth = object(vec![
        ("algorithm", text("hmac-sha256")),
        ("value", text(&value)),
        ("key_id", text("env")),
    ]);
    set(&mut manifest, "auth", auth);
    manifest
}

fn archive(scratch: &Scratch, name: &str, payload: &Path, manifest: &JsValue) -> PathBuf {
    let path = scratch.0.join(format!("{name}.ahb"));
    write_archive(payload, &path, manifest).unwrap();
    path
}

fn code(path: &Path) -> String {
    match verify_with_keys(path, &[key()], true) {
        Ok(_) => "accepted".to_owned(),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_written_archive_verifies_and_extracts() {
    let scratch = Scratch::new();
    let (payload, manifest) = build(&scratch);
    let path = archive(&scratch, "good", &payload, &signed(manifest));
    let read = verify_with_keys(&path, &[key()], true).unwrap();
    assert_eq!(read.id, ID);
    let staging = scratch.0.join("staging");
    let mut file = File::open(&path).unwrap();
    for (index, entry) in read.entries.iter().enumerate() {
        let out = stage_entry(&mut file, &read, entry, &staging).unwrap();
        assert_eq!(out, staging.join(&entry.name));
        let source = fs::read(scratch.0.join(format!("source-{index}"))).unwrap();
        assert_eq!(fs::read(out).unwrap(), source);
    }
    let mut small = read.entries[0].clone();
    small.raw_bytes -= 1;
    let target = scratch.0.join("small");
    let error = extract_entry(&mut file, &read, &small, &target).unwrap_err();
    assert_eq!(error.to_string(), "snapshot_entry_too_large");
    let mut wrong = read.entries[0].clone();
    wrong.raw_sha256 = read.entries[1].raw_sha256.clone();
    let target = scratch.0.join("wrong");
    let error = extract_entry(&mut file, &read, &wrong, &target).unwrap_err();
    assert_eq!(error.to_string(), "snapshot_restore_hash_mismatch");
}

/// The files the S4 prototype accepted and 1.0.1 rejects. The ninth, an id other than the
/// expected one, is refused by the restore preparation and not by `verify`.
#[test]
fn tampered_archives_are_rejected_with_the_reference_codes() {
    let scratch = Scratch::new();
    let (payload, base) = build(&scratch);
    let keep = std::env::var_os("HUB_STORE_AHB_DIR").map(PathBuf::from);
    let mut expected = Vec::new();
    let mut check = |name: &str, manifest: JsValue, want: &str| {
        let path = archive(&scratch, name, &payload, &manifest);
        assert_eq!(code(&path), want, "{name}");
        if let Some(dir) = &keep {
            fs::create_dir_all(dir).unwrap();
            fs::copy(&path, dir.join(format!("{name}.ahb"))).unwrap();
            expected.push(format!("{name} {want}"));
        }
    };
    let changed = |edit: &dyn Fn(&mut JsValue)| {
        let mut manifest = base.clone();
        edit(&mut manifest);
        signed(manifest)
    };
    let invalid = "snapshot_manifest_invalid";
    check("good", signed(base.clone()), "accepted");
    check(
        "version",
        changed(&|m| set(m, "version", number(2))),
        invalid,
    );
    check(
        "format",
        changed(&|m| set(m, "format", text("agenthub-snapshot-v2"))),
        invalid,
    );
    let mut algorithm = signed(base.clone());
    set(
        at(&mut algorithm, &["auth"]),
        "algorithm",
        text("hmac-sha1"),
    );
    check("algorithm", algorithm, invalid);
    let mut unknown = signed(base.clone());
    set(at(&mut unknown, &["auth"]), "key_id", text("nope"));
    check("key-id", unknown, "snapshot_auth_invalid");
    let mut upper = signed(base.clone());
    let value = at(&mut upper, &["auth", "value"]);
    let JsValue::String(hex) = value else {
        panic!("signature");
    };
    *value = text(&hex.to_string_lossy().to_uppercase());
    check("uppercase", upper, "snapshot_auth_invalid");
    check(
        "missing-hub",
        changed(&|m| {
            let JsValue::Array(databases) = at(m, &["databases"]) else {
                panic!("databases");
            };
            databases.remove(1);
        }),
        invalid,
    );
    check(
        "escape-original",
        changed(&|m| set(at(m, &["entries", "3"]), "name", text("originals/../../x"))),
        "snapshot_path_escape",
    );
    check(
        "escape-database",
        changed(&|m| set(at(m, &["databases", "0"]), "name", text("../m.sqlite"))),
        invalid,
    );
    check(
        "offset",
        changed(&|m| set(at(m, &["entries", "1"]), "offset", number(0))),
        "snapshot_entry_invalid",
    );
    check(
        "hash",
        changed(&|m| set(at(m, &["entries", "0"]), "sha256", text("00"))),
        "snapshot_entry_hash_mismatch",
    );
    if let Some(dir) = keep {
        fs::write(dir.join("expected.txt"), expected.join("\n")).unwrap();
    }
    let good = fs::read(archive(&scratch, "tail", &payload, &signed(base.clone()))).unwrap();
    let longer = scratch.0.join("longer.ahb");
    fs::write(&longer, [good.as_slice(), b"x"].concat()).unwrap();
    assert_eq!(code(&longer), "snapshot_trailing_data");
    let shorter = scratch.0.join("shorter.ahb");
    fs::write(&shorter, &good[..good.len() - 1]).unwrap();
    assert_eq!(code(&shorter), "snapshot_entry_invalid");
    fs::write(&shorter, &good[..40]).unwrap();
    assert_eq!(code(&shorter), invalid);
    fs::write(&shorter, b"AHUBSNAP2\n").unwrap();
    assert_eq!(code(&shorter), "snapshot_format_invalid");
}

#[test]
fn no_name_from_an_archive_leaves_the_staging_directory() {
    let scratch = Scratch::new();
    let (payload, manifest) = build(&scratch);
    let path = archive(&scratch, "good", &payload, &signed(manifest));
    let read = verify_with_keys(&path, &[key()], true).unwrap();
    let mut file = File::open(&path).unwrap();
    let staging = scratch.0.join("deep/staging");
    for name in [
        "",
        "/etc/x",
        "..",
        "originals/..",
        "originals/../../x",
        "originals/./x",
        "originals//x",
        "originals\\..\\x",
        "C:x",
        "originals/\0",
    ] {
        let mut entry = read.entries[3].clone();
        entry.name = name.to_owned();
        let error = stage_entry(&mut file, &read, &entry, &staging).unwrap_err();
        assert_eq!(error.to_string(), "snapshot_path_escape", "{name:?}");
    }
    assert!(!scratch.0.join("deep").exists());
    #[cfg(unix)]
    {
        fs::create_dir_all(&staging).unwrap();
        std::os::unix::fs::symlink(&scratch.0, staging.join("originals")).unwrap();
        let error = stage_entry(&mut file, &read, &read.entries[3], &staging).unwrap_err();
        assert_eq!(error.to_string(), "snapshot_path_escape");
        assert!(!scratch.0.join("ab").exists());
    }
}

#[test]
fn a_manifest_that_is_not_json_is_invalid() {
    let scratch = Scratch::new();
    let path = scratch.0.join("broken.ahb");
    for body in ["{]", "null", "[1]", "  "] {
        let mut data = MAGIC.to_vec();
        data.extend((body.len() as u32).to_le_bytes());
        data.extend(body.as_bytes());
        fs::write(&path, data).unwrap();
        assert_eq!(code(&path), "snapshot_manifest_invalid", "{body}");
    }
}
