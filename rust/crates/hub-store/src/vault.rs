//! Secret files of the data directory: private, atomically replaced and excluded from exports.

use crate::secret::Secret;
use crate::{Error, Result, durable};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_js::JsValue;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

const MAX_SECRET_BYTES: u64 = 64 * 1024;
const UNREADABLE: &str = "No se pudo leer una credencial local; revisá su configuración y permisos";

pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::rejected("random_unavailable"))?;
    Ok(bytes)
}

/// `pathToFileURL(path).href`.
fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    let text = format!("/{}", text.replace('\\', "/"));
    let mut url = String::from("file://");
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"!$&'()*+,-./:;=@_".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

/// A regular file closed to group and others, with the surrounding blanks removed.
fn read_private(path: &Path) -> Option<Secret<String>> {
    let info = fs::metadata(path).ok()?;
    if !info.is_file() || info.len() > MAX_SECRET_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if info.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    let content = String::from_utf8_lossy(&fs::read(path).ok()?).into_owned();
    let value = content.trim();
    (!value.is_empty()).then(|| Secret::new(value.to_owned()))
}

/// Shortest random part taken as a whole token; the ones written here have 43 characters.
const TOKEN_LENGTH: usize = 32;

fn new_bearer() -> Result<Secret<String>> {
    let token = URL_SAFE_NO_PAD.encode(random_bytes::<32>()?);
    Ok(Secret::new(format!("Bearer {token}")))
}

fn is_bearer(value: &str) -> bool {
    value.strip_prefix("Bearer ").is_some_and(|token| {
        token.len() >= TOKEN_LENGTH && token.bytes().all(|byte| byte.is_ascii_graphic())
    })
}

/// Gives the owner back the reading of a file of the hub, and closes it to the others.
fn readable_by_owner(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        if mode & 0o477 != 0o400 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Vault {
    directory: PathBuf,
}

/// Token of the local MCP endpoint and the reference that resolves it.
pub struct McpCredential {
    pub token: Secret<String>,
    pub reference: String,
}

impl Vault {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn secrets(&self) -> Result<PathBuf> {
        let secrets = self.directory.join("secrets");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&secrets)?;
        Ok(secrets)
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        let valid = (1..=100).contains(&key.len())
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !valid {
            return Err(Error::Rejected {
                code: "Nombre de credencial inválido".into(),
                status: 400,
            });
        }
        Ok(self.directory.join("secrets").join(format!("{key}.json")))
    }

    pub fn has(&self, key: &str) -> Result<bool> {
        Ok(self.path(key)?.exists())
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        match fs::remove_file(self.path(key)?) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    pub fn read(&self, key: &str) -> Result<Option<Secret<JsValue>>> {
        let path = self.path(key)?;
        if !path.exists() {
            return Ok(None);
        }
        read_private(&path)
            .and_then(|content| hub_js::parse(content.expose()).ok())
            .map(|value| Some(Secret::new(value)))
            .ok_or_else(|| Error::rejected(UNREADABLE))
    }

    pub fn save(&self, key: &str, value: &Secret<JsValue>) -> Result<()> {
        let path = self.path(key)?;
        self.secrets()?;
        let mut name = path.clone().into_os_string();
        name.push(format!(".{}.tmp", hex::encode(random_bytes::<8>()?)));
        let temporary = PathBuf::from(name);
        let written = durable::create_new(&temporary)
            .and_then(|mut file| file.write_all(hub_js::stringify(value.expose()).as_bytes()))
            .map_err(Error::from)
            .and_then(|()| durable::rename(&temporary, &path));
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    /// A token that is not whole is made again. With something else than a file in its place the
    /// token lasts as the process does, and what is there stays.
    pub fn mcp_credential(&self) -> Result<McpCredential> {
        let path = self.secrets()?.join("memory-mcp");
        let token = match fs::metadata(&path) {
            Ok(info) if !info.is_file() => new_bearer()?,
            found => {
                if found.is_ok() {
                    readable_by_owner(&path)?;
                }
                match read_private(&path).filter(|token| is_bearer(token.expose())) {
                    Some(token) => token,
                    None => {
                        let token = new_bearer()?;
                        let target = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                        durable::publish(&target, token.expose().as_bytes())?;
                        token
                    }
                }
            }
        };
        Ok(McpCredential {
            token,
            reference: file_url(&std::path::absolute(&path)?),
        })
    }
}
