//! Generic credentials of the Windows Credential Manager, stored as 1.0.1 stores them: the
//! secret as UTF-16LE without terminator, `LOCAL_MACHINE` persistence.
//! https://learn.microsoft.com/en-us/windows/win32/api/wincred/ns-wincred-credentialw

#![allow(unsafe_code)]

use crate::secret::Secret;
use std::io;
use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW, CredWriteW,
};
use zeroize::Zeroizing;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// `Ok(None)` when there is no credential named `target`.
pub(crate) fn read(target: &str) -> io::Result<Option<Secret<String>>> {
    let name = wide(target);
    let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `name` is terminated and `credential` is a valid destination.
    if unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &raw mut credential) } == 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(code) if u32::try_from(code) == Ok(ERROR_NOT_FOUND) => Ok(None),
            _ => Err(error),
        };
    }
    // SAFETY: a successful read returns a structure that stays valid until `CredFree`, with a
    // blob of `CredentialBlobSize` bytes when that size is not zero.
    let units: Zeroizing<Vec<u16>> = Zeroizing::new(unsafe {
        let found = &*credential;
        let size = found.CredentialBlobSize as usize;
        let blob = if size == 0 {
            &[][..]
        } else {
            std::slice::from_raw_parts(found.CredentialBlob, size)
        };
        blob.as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect()
    });
    // SAFETY: allocated by `CredReadW` and not used afterwards.
    unsafe { CredFree(credential.cast()) };
    // Room for every unit up front: a string that grows leaves copies of the secret behind.
    let mut value = Zeroizing::new(String::with_capacity(units.len() * 3));
    value.extend(
        char::decode_utf16(units.iter().copied())
            .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER)),
    );
    // 1.0.1 drops a leading byte order mark from what it reads.
    let value = value.strip_prefix('\u{feff}').unwrap_or(&value);
    Ok(Some(Secret::new(value.to_owned())))
}

/// Creates or replaces the credential `target`.
pub(crate) fn write(target: &str, account: &str, value: &Secret<String>) -> io::Result<()> {
    let mut name = wide(target);
    let mut user = wide(account);
    let mut blob: Vec<u8> = value
        .expose()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    // SAFETY: plain data for which all zeroes is a valid value.
    let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = name.as_mut_ptr();
    credential.UserName = user.as_mut_ptr();
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    credential.CredentialBlob = blob.as_mut_ptr();
    credential.CredentialBlobSize = u32::try_from(blob.len()).map_err(io::Error::other)?;
    // SAFETY: every pointer of `credential` refers to a buffer that outlives the call.
    let written = unsafe { CredWriteW(&raw const credential, 0) };
    let outcome = if written == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    blob.fill(0);
    outcome
}

/// Against the scripts of 1.0.1 themselves. They write to the store of the account, so they run
/// only on CI, under names of their own.
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use base64::Engine as _;
    use std::process::{Command, Output};
    use windows_sys::Win32::Security::Credentials::CredDeleteW;

    fn script(name: &str) -> String {
        let source = include_str!(concat!(
            env!("AGENTHUB_REFERENCE"),
            "/packages/memory/src/os-secret.ts"
        ));
        let start = format!("const {name} = `");
        let body = &source[source.find(&start).unwrap() + start.len()..];
        // The literals have no interpolation and no escaped characters.
        body[..body.find('`').unwrap()].replace("\r\n", "\n")
    }

    fn powershell(name: &str, variables: &[(&str, &str)]) -> Output {
        let encoded: Vec<u8> = script(name)
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        Command::new(format!(
            r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe"
        ))
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
        ])
        .arg("-EncodedCommand")
        .arg(base64::engine::general_purpose::STANDARD.encode(encoded))
        .envs(variables.iter().copied())
        .output()
        .unwrap()
    }

    fn delete(target: &str) {
        let name = wide(target);
        // SAFETY: `name` is terminated.
        unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) };
    }

    #[test]
    fn credentials_are_interchangeable_with_1_0_1() {
        if std::env::var_os("CI").is_none() {
            return;
        }
        let target = format!("agenthub-backup-auth-test/{}", uuid::Uuid::new_v4());
        let read_1_0_1 = || {
            let output = powershell("WINDOWS_READ", &[("AGENTHUB_BACKUP_TARGET", &target)]);
            (output.status.code(), output.stdout)
        };
        assert!(read(&target).unwrap().is_none());
        assert_eq!(read_1_0_1().0, Some(2));

        let ours = Secret::new("v1.generation.written-here".to_owned());
        write(&target, "backup-auth", &ours).unwrap();
        let (status, stdout) = read_1_0_1();
        assert_eq!(status, Some(0));
        let text = String::from_utf8(stdout).unwrap();
        assert_eq!(text.trim_start_matches('\u{feff}'), ours.expose());

        let theirs = "v1.generation.written-by-1-0-1";
        let written = powershell(
            "WINDOWS_WRITE",
            &[
                ("AGENTHUB_BACKUP_TARGET", &target),
                ("AGENTHUB_BACKUP_ACCOUNT", "backup-auth"),
                ("AGENTHUB_BACKUP_SECRET", theirs),
            ],
        );
        assert!(written.status.success());
        assert_eq!(read(&target).unwrap().unwrap().expose(), theirs);
        delete(&target);
    }
}
