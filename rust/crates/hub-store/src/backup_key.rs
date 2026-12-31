//! Signing keys of the backups, as `os-secret.ts` keeps them in the system credential store.
//!
//! `AGENTHUB_BACKUP_AUTH_KEY` overrides the store. The Windows credential store is not ported.

use crate::locks::{LockOptions, acquire_file_lock};
use crate::secret::Secret;
use crate::vault::{Vault, random_bytes};
use crate::{Error, Result};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_js::JsValue;
#[cfg(not(windows))]
use std::io::{Read, Write};
#[cfg(not(windows))]
use std::process::{Command, Stdio};
#[cfg(not(windows))]
use std::thread;
#[cfg(not(windows))]
use std::time::{Duration, Instant};

const SERVICE: &str = "agenthub-backup-auth";
const ACCOUNT: &str = "backup-auth";
const PREVIOUS_ACCOUNT: &str = "backup-auth-previous";
const LEGACY_VAULT_KEY: &str = "backup-auth-key";
const LOCAL_KEY: &str = "backup-auth-linux";
#[cfg(not(windows))]
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct BackupAuthKey {
    pub key: Secret<[u8; 32]>,
    pub generation: String,
}

impl BackupAuthKey {
    fn same_key(&self, other: &Self) -> bool {
        self.key.expose() == other.key.expose()
    }

    fn same(&self, other: &Self) -> bool {
        self.generation == other.generation && self.same_key(other)
    }
}

fn failure(code: &str) -> Error {
    Error::rejected(code)
}

/// 32 bytes written as 43 base64url characters.
fn decode_key(text: &str) -> Option<[u8; 32]> {
    if text.len() != 43 {
        return None;
    }
    // The trailing bits of the last character are ignored, as `Buffer.from` ignores them.
    let lenient = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(true),
    );
    lenient.decode(text).ok()?.try_into().ok()
}

fn generation_name(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn named(generation: &str, key: [u8; 32]) -> BackupAuthKey {
    BackupAuthKey {
        key: Secret::new(key),
        generation: generation.to_owned(),
    }
}

fn encode_envelope(key: &BackupAuthKey) -> Secret<String> {
    let encoded = URL_SAFE_NO_PAD.encode(key.key.expose());
    Secret::new(format!("v1.{}.{encoded}", key.generation))
}

fn decode_envelope(value: &str) -> Option<BackupAuthKey> {
    if let Some(key) = decode_key(value) {
        return Some(named("legacy", key));
    }
    let (generation, key) = value.strip_prefix("v1.")?.split_once('.')?;
    generation_name(generation)
        .then(|| decode_key(key).map(|key| named(generation, key)))
        .flatten()
}

fn encode_previous(keys: &[BackupAuthKey]) -> Secret<String> {
    let items = keys
        .iter()
        .map(|item| {
            let encoded = URL_SAFE_NO_PAD.encode(item.key.expose());
            JsValue::Object(vec![
                (
                    "generation".into(),
                    JsValue::String(item.generation.as_str().into()),
                ),
                ("key".into(), JsValue::String(encoded.as_str().into())),
            ])
        })
        .collect();
    let payload = hub_js::stringify(&JsValue::Array(items));
    Secret::new(format!("v1p.{}", URL_SAFE_NO_PAD.encode(payload)))
}

fn decode_previous(value: &str) -> Option<Vec<BackupAuthKey>> {
    let payload = URL_SAFE_NO_PAD.decode(value.strip_prefix("v1p.")?).ok()?;
    let JsValue::Array(items) = hub_js::parse(&String::from_utf8_lossy(&payload)).ok()? else {
        return None;
    };
    items
        .iter()
        .map(|item| {
            let text = |name: &str| match item.get(name) {
                Some(JsValue::String(text)) => text.to_utf8(),
                _ => None,
            };
            let generation = text("generation").filter(|g| generation_name(g))?;
            Some(named(&generation, decode_key(&text("key")?)?))
        })
        .collect()
}

#[cfg(not(windows))]
struct Output {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

#[cfg(not(windows))]
/// Runs a credential tool with a deadline; `None` when it could not run to an end.
fn run(program: &str, arguments: &[&str], input: Option<&str>) -> Option<Output> {
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        stdin.write_all(input.as_bytes()).ok()?;
    }
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    // The answers are a few hundred bytes, which the pipe buffers hold until the tool exits.
    let status = loop {
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let (mut stdout, mut stderr) = (String::new(), String::new());
    child.stdout.take()?.read_to_string(&mut stdout).ok()?;
    child.stderr.take()?.read_to_string(&mut stderr).ok()?;
    Some(Output {
        status: status.code(),
        stdout,
        stderr,
    })
}

/// A build for development answers as if the system had no store, unless
/// `AGENTHUB_SYSTEM_CREDENTIALS` is set: a test does not reach the entries of who runs it.
fn has_store() -> bool {
    !cfg!(debug_assertions) || std::env::var_os("AGENTHUB_SYSTEM_CREDENTIALS").is_some()
}

/// `Ok(None)` when the entry does not exist.
fn store_read(account: &str) -> Result<Option<Secret<String>>> {
    if !has_store() {
        return Err(failure("backup_auth_key_unavailable"));
    }
    system_read(account)
}

fn store_write(account: &str, value: &Secret<String>, exclusive: bool) -> Result<()> {
    if !has_store() {
        return Err(failure("backup_keychain_write_failed"));
    }
    system_write(account, value, exclusive)
}

#[cfg(windows)]
fn system_read(account: &str) -> Result<Option<Secret<String>>> {
    crate::wincred::read(&format!("{SERVICE}/{account}"))
        .map_err(|_| failure("backup_auth_key_unavailable"))
}

#[cfg(windows)]
fn system_write(account: &str, value: &Secret<String>, exclusive: bool) -> Result<()> {
    let failed = || failure("backup_keychain_write_failed");
    if exclusive && store_read(account)?.is_some() {
        return Err(failed());
    }
    crate::wincred::write(&format!("{SERVICE}/{account}"), account, value).map_err(|_| failed())
}

#[cfg(not(windows))]
fn system_read(account: &str) -> Result<Option<Secret<String>>> {
    let output = if cfg!(target_os = "macos") {
        let arguments = ["find-generic-password", "-s", SERVICE, "-a", account, "-w"];
        run("security", &arguments, None)
    } else if cfg!(target_os = "linux") {
        let arguments = ["lookup", "service", SERVICE, "account", account];
        run("secret-tool", &arguments, None)
    } else {
        None
    };
    let unavailable = || failure("backup_auth_key_unavailable");
    let output = output.ok_or_else(unavailable)?;
    if output.status == Some(0) {
        let value = output.stdout.strip_suffix('\n').unwrap_or(&output.stdout);
        return Ok(Some(Secret::new(value.to_owned())));
    }
    let absent = if cfg!(target_os = "macos") {
        output.status == Some(44)
            || output
                .stderr
                .to_ascii_lowercase()
                .contains("could not be found")
    } else {
        output.status == Some(1) && output.stderr.trim().is_empty()
    };
    if absent { Ok(None) } else { Err(unavailable()) }
}

#[cfg(not(windows))]
fn system_write(account: &str, value: &Secret<String>, exclusive: bool) -> Result<()> {
    let failed = || failure("backup_keychain_write_failed");
    if exclusive && store_read(account)?.is_some() {
        return Err(failed());
    }
    let output = if cfg!(target_os = "macos") {
        let verb = if exclusive {
            "add-generic-password"
        } else {
            "add-generic-password -U"
        };
        // Through standard input, so that the value never shows in the process list.
        let command = format!("{verb} -s {SERVICE} -a {account} -w {}\n", value.expose());
        run("security", &["-i"], Some(&command))
    } else if cfg!(target_os = "linux") {
        let label = "--label=Agent Hub backup key";
        let arguments = ["store", label, "service", SERVICE, "account", account];
        run("secret-tool", &arguments, Some(value.expose()))
    } else {
        None
    };
    match output {
        Some(output) if output.status == Some(0) => Ok(()),
        _ => Err(failed()),
    }
}

fn read_key(account: &str) -> Result<Option<BackupAuthKey>> {
    store_read(account)?
        .map(|value| {
            decode_envelope(value.expose()).ok_or_else(|| failure("backup_auth_key_corrupt"))
        })
        .transpose()
}

fn read_previous() -> Result<Vec<BackupAuthKey>> {
    match store_read(PREVIOUS_ACCOUNT)? {
        None => Ok(Vec::new()),
        Some(value) => {
            decode_previous(value.expose()).ok_or_else(|| failure("backup_auth_key_corrupt"))
        }
    }
}

fn read_legacy(vault: &Vault) -> Result<Option<BackupAuthKey>> {
    let Some(entry) = vault.read(LEGACY_VAULT_KEY)? else {
        return Ok(None);
    };
    // A falsy `key` counts as absent; anything else has to be the encoded key.
    let text = match entry.expose().get("key") {
        None | Some(JsValue::Null | JsValue::Bool(false)) => return Ok(None),
        Some(JsValue::Number(x)) if *x == 0.0 => return Ok(None),
        Some(JsValue::String(text)) if text.units().is_empty() => return Ok(None),
        Some(JsValue::String(text)) => text.to_utf8(),
        Some(_) => None,
    };
    text.and_then(|text| decode_key(&text))
        .map(|key| Some(named("legacy", key)))
        .ok_or_else(|| failure("backup_auth_key_corrupt"))
}

fn environment_key() -> Result<Option<BackupAuthKey>> {
    match std::env::var("AGENTHUB_BACKUP_AUTH_KEY") {
        Ok(value) if !value.trim().is_empty() => decode_key(value.trim())
            .map(|key| Some(named("env", key)))
            .ok_or_else(|| failure("backup_auth_key_invalid")),
        _ => Ok(None),
    }
}

fn unique(keys: Vec<BackupAuthKey>) -> Vec<BackupAuthKey> {
    let mut result: Vec<BackupAuthKey> = Vec::new();
    for key in keys {
        if !result.iter().any(|existing| existing.same(&key)) {
            result.push(key);
        }
    }
    result
}

fn same_list(a: &[BackupAuthKey], b: &[BackupAuthKey]) -> bool {
    let mut remaining: Vec<&BackupAuthKey> = b.iter().collect();
    a.len() == b.len()
        && a.iter().all(|item| {
            let found = remaining.iter().position(|other| other.same(item));
            found.map(|index| remaining.remove(index)).is_some()
        })
}

fn verify_write(account: &str, expected: &BackupAuthKey) -> Result<()> {
    match read_key(account)? {
        Some(stored) if stored.same(expected) => Ok(()),
        _ => Err(failure("backup_keychain_write_failed")),
    }
}

fn with_lock<T>(vault: &Vault, action: impl FnOnce() -> Result<T>) -> Result<T> {
    let path = vault.directory().join(".backup-auth.lock");
    let _held = acquire_file_lock(&path, LockOptions::default())?;
    action()
}

fn create_key() -> Result<BackupAuthKey> {
    Ok(named(
        &uuid::Uuid::new_v4().to_string(),
        random_bytes::<32>()?,
    ))
}

fn delete_legacy(vault: &Vault) -> Result<()> {
    vault.delete(LEGACY_VAULT_KEY)?;
    if vault.has(LEGACY_VAULT_KEY)? {
        return Err(failure("backup_auth_key_migration_failed"));
    }
    Ok(())
}

/// Never signs with a plaintext legacy key of the vault.
fn stored_key(vault: &Vault, create: bool) -> Result<Option<BackupAuthKey>> {
    let current = read_key(ACCOUNT)?;
    let legacy = read_legacy(vault)?;
    if let Some(current) = current {
        if let (Some(legacy), true) = (legacy, create) {
            // Finishes an interrupted migration before signing.
            let previous = read_previous()?;
            if !previous.iter().any(|item| item.same(&legacy)) {
                let next = unique(previous.into_iter().chain([legacy]).collect());
                store_write(PREVIOUS_ACCOUNT, &encode_previous(&next), false)?;
                if !same_list(&read_previous()?, &next) {
                    return Err(failure("backup_auth_key_migration_failed"));
                }
            }
            delete_legacy(vault)?;
        }
        return Ok(Some(current));
    }
    if let Some(legacy) = legacy {
        if !create {
            return Ok(Some(legacy));
        }
        let migrated = BackupAuthKey {
            key: legacy.key,
            generation: uuid::Uuid::new_v4().to_string(),
        };
        store_write(ACCOUNT, &encode_envelope(&migrated), true)?;
        verify_write(ACCOUNT, &migrated)?;
        delete_legacy(vault)?;
        return Ok(Some(migrated));
    }
    if !create {
        return Ok(None);
    }
    let created = create_key()?;
    store_write(ACCOUNT, &encode_envelope(&created), true)?;
    verify_write(ACCOUNT, &created)?;
    Ok(Some(created))
}

/// File key used on Linux without an unlocked Secret Service; once created it stays in use.
#[cfg(target_os = "linux")]
fn linux_key(vault: &Vault, create: bool) -> Result<Option<BackupAuthKey>> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let unavailable = || failure("backup_local_key_unavailable");
    let directory = vault.directory().join("secrets");
    let file = directory.join(format!("{LOCAL_KEY}.json"));
    if create {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .map_err(|_| unavailable())?;
    }
    let entry = std::fs::symlink_metadata(&file).ok();
    if entry.is_none() && !create {
        return Ok(None);
    }
    let parent = std::fs::symlink_metadata(&directory).map_err(|_| unavailable())?;
    // `/proc/self` belongs to the effective user of this process.
    let owner = std::fs::metadata("/proc/self")
        .map_err(|_| unavailable())?
        .uid();
    if !parent.is_dir() || parent.uid() != owner || parent.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    match entry {
        None => {
            let mut generated = create_key()?;
            generated.generation = format!("local_{}", generated.generation);
            let text = encode_envelope(&generated);
            let value = Secret::new(JsValue::String(text.expose().as_str().into()));
            vault.save(LOCAL_KEY, &value)?;
        }
        Some(entry)
            if !entry.is_file()
                || entry.nlink() != 1
                || entry.uid() != parent.uid()
                || entry.mode() & 0o077 != 0 =>
        {
            return Err(unavailable());
        }
        Some(_) => {}
    }
    let value = vault.read(LOCAL_KEY).map_err(|_| unavailable())?;
    let local = match value.as_ref().map(Secret::expose) {
        Some(JsValue::String(text)) => text.to_utf8().and_then(|text| decode_envelope(&text)),
        _ => None,
    };
    local
        .filter(|key| key.generation.starts_with("local_"))
        .map(Some)
        .ok_or_else(unavailable)
}

#[cfg(not(target_os = "linux"))]
fn linux_key(_vault: &Vault, _create: bool) -> Result<Option<BackupAuthKey>> {
    let _ = LOCAL_KEY;
    Ok(None)
}

/// The current signing key, created on request.
pub fn backup_auth_key(vault: &Vault, create: bool) -> Result<Option<BackupAuthKey>> {
    if let Some(key) = environment_key()? {
        return Ok(Some(key));
    }
    with_lock(vault, || {
        if let Some(local) = linux_key(vault, false)? {
            return Ok(Some(local));
        }
        match stored_key(vault, create) {
            Err(Error::Rejected { code, .. })
                if cfg!(target_os = "linux")
                    && matches!(
                        code.as_str(),
                        "backup_auth_key_unavailable" | "backup_keychain_write_failed"
                    ) =>
            {
                linux_key(vault, create)
            }
            other => other,
        }
    })
}

fn verification_keys(vault: &Vault) -> Result<Vec<BackupAuthKey>> {
    let mut keys: Vec<BackupAuthKey> = read_key(ACCOUNT)?.into_iter().collect();
    keys.extend(read_previous()?);
    keys.extend(read_legacy(vault)?);
    Ok(unique(keys))
}

/// Every key that can verify an existing backup, newest first.
pub fn backup_auth_keys(vault: &Vault, generation: Option<&str>) -> Result<Vec<BackupAuthKey>> {
    if matches!(generation, None | Some("env")) {
        if let Some(key) = environment_key()? {
            return Ok(vec![key]);
        }
        if generation == Some("env") {
            return Ok(Vec::new());
        }
    }
    with_lock(vault, || {
        if generation.is_some_and(|g| g.starts_with("local_")) {
            return Ok(linux_key(vault, false)?.into_iter().collect());
        }
        let local = match generation {
            None => linux_key(vault, false)?,
            Some(_) => None,
        };
        let Some(local) = local else {
            return verification_keys(vault);
        };
        match verification_keys(vault) {
            Ok(keys) => Ok([local].into_iter().chain(keys).collect()),
            Err(error) if error.to_string() == "backup_auth_key_unavailable" => Ok(vec![local]),
            Err(error) => Err(error),
        }
    })
}

/// Replaces the signing key and keeps the earlier generations for verification.
pub fn rotate_backup_auth_key(vault: &Vault) -> Result<BackupAuthKey> {
    with_lock(vault, || {
        let current = read_key(ACCOUNT)?.ok_or_else(|| failure("backup_auth_key_unavailable"))?;
        let next = unique(read_previous()?.into_iter().chain([current]).collect());
        store_write(PREVIOUS_ACCOUNT, &encode_previous(&next), false)?;
        if !same_list(&read_previous()?, &next) {
            return Err(failure("backup_keychain_write_failed"));
        }
        let created = create_key()?;
        store_write(ACCOUNT, &encode_envelope(&created), false)?;
        verify_write(ACCOUNT, &created)?;
        Ok(created)
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn legacy_key_entries_read_as_in_1_0_1() {
        let root = std::env::temp_dir().join(format!("hub-legacy-{}", uuid::Uuid::new_v4()));
        let vault = Vault::new(&root);
        let read = |json: &str| {
            let entry = Secret::new(hub_js::parse(json).unwrap());
            vault.save(LEGACY_VAULT_KEY, &entry).unwrap();
            read_legacy(&vault).map(|key| key.is_some())
        };
        for absent in ["{}", r#"{"key":""}"#, r#"{"key":0}"#, r#"{"key":null}"#] {
            assert!(!read(absent).unwrap(), "{absent}");
        }
        for corrupt in [
            r#"{"key":5}"#,
            r#"{"key":true}"#,
            r#"{"key":{}}"#,
            r#"{"key":"x"}"#,
        ] {
            let error = read(corrupt).unwrap_err().to_string();
            assert_eq!(error, "backup_auth_key_corrupt", "{corrupt}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
