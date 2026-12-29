//! `secrets.ts`: secret references, local backends and the caching resolver.
//!
//! A reference is `<backend>://<path>` and names a secret; the catalog never carries values.
//! Errors name the reference and the reason, never the value. A reference without a scheme may be
//! the secret itself, so it is not repeated.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use hub_contracts::Secret;

pub const NO_SCHEME_REASON: &str = "la referencia no declara esquema. Se espera '<backend>://<ruta>', por ejemplo \
keychain://agenthub/github-token, env://GITHUB_TOKEN o file:///ruta/absoluta/al/secreto. \
Un valor literal se rechaza a proposito: el catalogo lleva el NOMBRE del secreto, nunca el secreto";

pub const DEFAULT_TTL: Duration = Duration::from_millis(60_000);
pub const DEFAULT_KEYCHAIN_SERVICE: &str = "agenthub";
/// Any group or other bit exposes the secret to other processes.
pub const FORBIDDEN_MODE_BITS: u32 = 0o077;
pub const MAX_SECRET_BYTES: u64 = 64 * 1024;

const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretErrorKind {
    Ref,
    NotFound,
    Backend,
}

#[derive(Debug)]
pub struct SecretError {
    pub kind: SecretErrorKind,
    pub key: String,
    pub reference: String,
    pub reason: String,
}

impl SecretError {
    fn new(
        kind: SecretErrorKind,
        key: &str,
        reference: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            key: key.to_owned(),
            reference: reference.into(),
            reason: reason.into(),
        }
    }
}

impl fmt::Display for SecretError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.key.is_empty() {
            formatter.write_str("la referencia")?;
        } else {
            write!(formatter, "secret_refs[\"{}\"]", self.key)?;
        }
        if !self.reference.is_empty() {
            write!(formatter, " -> {}", self.reference)?;
        }
        write!(formatter, ": {}", self.reason)
    }
}

impl std::error::Error for SecretError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretRef {
    pub scheme: String,
    pub path: String,
    pub key: String,
}

impl SecretRef {
    fn text(&self) -> String {
        format!("{}://{}", self.scheme, self.path)
    }

    fn error(&self, kind: SecretErrorKind, reason: impl Into<String>) -> SecretError {
        SecretError::new(kind, &self.key, self.text(), reason)
    }
}

/// `String.prototype.trim`, whose whitespace set includes U+FEFF and excludes U+0085.
fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace()))
}

pub fn parse_ref(reference: &str, key: &str) -> Result<SecretRef, SecretError> {
    let refuse = |reference: &str, reason: &str| {
        Err(SecretError::new(
            SecretErrorKind::Ref,
            key,
            reference,
            reason,
        ))
    };
    let raw = trim(reference);
    if raw.is_empty() {
        return refuse("", "la referencia esta vacia");
    }
    let Some((scheme, path)) = raw
        .split_once("://")
        .filter(|(scheme, _)| is_scheme(scheme))
    else {
        return refuse("", NO_SCHEME_REASON);
    };
    let scheme = scheme.to_ascii_lowercase();
    if trim(path).is_empty() {
        return refuse(
            &format!("{scheme}://"),
            "la referencia no indica ninguna ruta tras el esquema",
        );
    }
    Ok(SecretRef {
        scheme,
        path: path.to_owned(),
        key: key.to_owned(),
    })
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

fn is_env_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// HTTP header name token (RFC 9110).
fn is_header_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c))
}

/// A local store of secrets, identified by its scheme. `get` is synchronous and may block.
pub trait SecretBackend: Send + Sync {
    fn scheme(&self) -> &str;
    fn get(&self, reference: &SecretRef) -> Result<Secret, SecretError>;
}

/// `env://`: variables of the gateway process.
pub struct EnvBackend {
    environ: HashMap<String, String>,
}

impl EnvBackend {
    pub fn new(environ: HashMap<String, String>) -> Self {
        Self { environ }
    }

    pub fn from_process() -> Self {
        Self::new(
            std::env::vars_os()
                .map(|(name, value)| {
                    (
                        name.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        )
    }
}

impl SecretBackend for EnvBackend {
    fn scheme(&self) -> &str {
        "env"
    }

    fn get(&self, reference: &SecretRef) -> Result<Secret, SecretError> {
        let name = trim(&reference.path);
        if !is_env_name(name) {
            return Err(reference.error(
                SecretErrorKind::Ref,
                format!("'{name}' no es un nombre valido de variable de entorno"),
            ));
        }
        match self.environ.get(name) {
            None => Err(reference.error(
                SecretErrorKind::NotFound,
                format!("la variable {name} no esta definida en el proceso del gateway"),
            )),
            Some(value) if value.is_empty() => Err(reference.error(
                SecretErrorKind::NotFound,
                format!("la variable {name} esta definida pero vacia"),
            )),
            Some(value) if value.contains('\0') => Err(reference.error(
                SecretErrorKind::Backend,
                format!("el valor de {name} tiene un byte nulo y no se puede usar"),
            )),
            Some(value) => Ok(Secret::new(value.as_str())),
        }
    }
}

/// `file://`: one file per secret, readable only by its owner.
pub struct FileSecretBackend;

impl SecretBackend for FileSecretBackend {
    fn scheme(&self) -> &str {
        "file"
    }

    fn get(&self, reference: &SecretRef) -> Result<Secret, SecretError> {
        let path = resolve_path(reference)?;
        let shown = path.display();
        let info = std::fs::metadata(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                reference.error(
                    SecretErrorKind::NotFound,
                    format!("el archivo del secreto no existe: {shown}"),
                )
            } else {
                reference.error(
                    SecretErrorKind::Backend,
                    format!("no se pudo consultar {shown}: {}", errno_name(error.kind())),
                )
            }
        })?;
        if !info.is_file() {
            return Err(reference.error(
                SecretErrorKind::Backend,
                format!("{shown} no es un archivo regular"),
            ));
        }
        // Windows protects the file with ACLs and reports no POSIX mode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = info.permissions().mode() & 0o777;
            if mode & FORBIDDEN_MODE_BITS != 0 {
                return Err(reference.error(
                    SecretErrorKind::Backend,
                    format!(
                        "{shown} tiene permisos {mode:04o} y se exige 0600: tal como esta, \
                         otro usuario o cualquier proceso del grupo puede leer el secreto. Se corrige con: chmod 600 {shown}"
                    ),
                ));
            }
        }
        if info.len() > MAX_SECRET_BYTES {
            return Err(reference.error(
                SecretErrorKind::Backend,
                format!(
                    "{shown} pesa {} bytes; un secreto no puede superar {MAX_SECRET_BYTES}",
                    info.len()
                ),
            ));
        }
        let bytes = std::fs::read(&path).map_err(|_| {
            reference.error(SecretErrorKind::Backend, format!("no se pudo leer {shown}"))
        })?;
        let text = String::from_utf8_lossy(&bytes);
        let value = trim(&text);
        if value.is_empty() {
            return Err(reference.error(
                SecretErrorKind::NotFound,
                format!("{shown} existe pero esta vacio"),
            ));
        }
        Ok(Secret::new(value))
    }
}

fn errno_name(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::NotADirectory => "ENOTDIR",
        ErrorKind::InvalidFilename => "ENAMETOOLONG",
        _ => "error",
    }
}

/// The host of a `file://` reference must be empty: on Windows it would name a UNC path.
fn resolve_path(reference: &SecretRef) -> Result<PathBuf, SecretError> {
    let raw = trim(&reference.path);
    if raw.contains('\0') || raw.contains("%00") {
        return Err(reference.error(
            SecretErrorKind::Ref,
            "la ruta del secreto tiene un byte nulo",
        ));
    }
    secret_file_path(raw, cfg!(windows))
        .map(PathBuf::from)
        .ok_or_else(|| {
            reference.error(
                SecretErrorKind::Ref,
                "se espera una ruta absoluta con la forma file:///ruta/al/secreto (tres barras: el host va vacio)",
            )
        })
}

/// `secretFilePath`: a local absolute path from the part after `file://`, percent-decoded once.
/// Encoded separators, encoded NUL, malformed escapes and UNC forms are refused.
pub fn secret_file_path(raw: &str, windows: bool) -> Option<String> {
    let lowered = raw.to_ascii_lowercase();
    if !raw.starts_with('/')
        || raw.starts_with("//")
        || raw.contains(['\\', '\0'])
        || lowered.contains("%00")
    {
        return None;
    }
    let escaped = raw.replace('?', "%3F").replace('#', "%23");
    let url = url::Url::parse(&format!("file://{escaped}")).ok()?;
    let encoded = url.path();
    let lowered = encoded.to_ascii_lowercase();
    if lowered.contains("%2f") || (windows && lowered.contains("%5c")) {
        return None;
    }
    let decoded = percent_decode(encoded)?;
    if !windows {
        return Some(decoded);
    }
    let native = decoded.replace('/', "\\");
    let mut chars = native.chars().skip(1);
    let drive = chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.next() == Some(':');
    drive.then(|| native.chars().skip(1).collect())
}

/// `decodeURIComponent`: every `%` needs two hex digits and the result must be UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut out = Vec::with_capacity(text.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            out.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            out.push(byte);
        }
    }
    String::from_utf8(out).ok()
}

/// Returns the stored value of `service`/`account`, `None` when there is no entry.
pub type KeychainLookup = Box<dyn Fn(&str, &str) -> Result<Option<Secret>, String> + Send + Sync>;

/// `keychain://[service/]account`: the system keychain, read through the native tools.
pub struct KeychainBackend {
    default_service: String,
    lookup: KeychainLookup,
}

impl KeychainBackend {
    pub fn new(default_service: impl Into<String>, lookup: KeychainLookup) -> Self {
        Self {
            default_service: default_service.into(),
            lookup,
        }
    }

    pub fn native() -> Self {
        Self::new(DEFAULT_KEYCHAIN_SERVICE, Box::new(native_lookup))
    }

    fn split<'a>(&'a self, path: &'a str) -> (&'a str, &'a str) {
        let clean = trim(path).trim_matches('/');
        match clean.split_once('/') {
            Some((service, account)) if !service.is_empty() => (service, account),
            Some((_, account)) => (&self.default_service, account),
            None => (&self.default_service, clean),
        }
    }
}

impl SecretBackend for KeychainBackend {
    fn scheme(&self) -> &str {
        "keychain"
    }

    fn get(&self, reference: &SecretRef) -> Result<Secret, SecretError> {
        let (service, account) = self.split(&reference.path);
        let value = (self.lookup)(service, account).map_err(|detail| {
            reference.error(
                SecretErrorKind::Backend,
                format!("el llavero fallo de forma inesperada ({detail})"),
            )
        })?;
        match value {
            None => Err(reference.error(
                SecretErrorKind::NotFound,
                format!("el llavero no tiene una entrada para el servicio '{service}' y la cuenta '{account}'"),
            )),
            Some(value) if value.expose().is_empty() => Err(reference.error(
                SecretErrorKind::NotFound,
                format!("la entrada '{service}/{account}' existe en el llavero pero esta vacia"),
            )),
            Some(value) => Ok(value),
        }
    }
}

/// CredReadW through P/Invoke from the Windows PowerShell that ships with the system.
/// A generic credential blob written by cmdkey or the control panel is UTF-16LE.
const WINDOWS_CREDENTIAL_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class AgentHubCredential {
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct CREDENTIAL {
    public int Flags; public int Type; public string TargetName; public string Comment;
    public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
    public int CredentialBlobSize; public IntPtr CredentialBlob; public int Persist;
    public int AttributeCount; public IntPtr Attributes; public string TargetAlias; public string UserName;
  }
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
  static extern bool CredReadW(string target, int type, int flags, out IntPtr credential);
  [DllImport("advapi32.dll")]
  static extern void CredFree(IntPtr credential);
  public static string Read(string target) {
    IntPtr pointer;
    if (!CredReadW(target, 1, 0, out pointer)) return null;
    try {
      CREDENTIAL credential = (CREDENTIAL)Marshal.PtrToStructure(pointer, typeof(CREDENTIAL));
      return credential.CredentialBlobSize == 0 ? "" : Marshal.PtrToStringUni(credential.CredentialBlob, credential.CredentialBlobSize / 2);
    } finally { CredFree(pointer); }
  }
}
'@
$value = [AgentHubCredential]::Read($env:AGENTHUB_CREDENTIAL_TARGET)
if ($null -eq $value) { exit 2 }
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
[Console]::Out.Write($value)
"#;

fn native_lookup(service: &str, account: &str) -> Result<Option<Secret>, String> {
    if cfg!(windows) {
        windows_lookup(service, account)
    } else if cfg!(target_os = "macos") {
        let found = Command::new("security")
            .args(["find-generic-password", "-s", service, "-a", account, "-w"])
            .output();
        Ok(found
            .ok()
            .filter(|out| out.status.success())
            .map(|out| secret_line(&out.stdout)))
    } else {
        let found = Command::new("secret-tool")
            .args(["lookup", "service", service, "account", account])
            .output();
        Ok(found
            .ok()
            .filter(|out| out.status.success() && !out.stdout.is_empty())
            .map(|out| secret_line(&out.stdout)))
    }
}

fn secret_line(stdout: &[u8]) -> Secret {
    let text = String::from_utf8_lossy(stdout);
    Secret::new(text.strip_suffix('\n').unwrap_or(&text))
}

fn windows_lookup(service: &str, account: &str) -> Result<Option<Secret>, String> {
    let root = std::env::var("SystemRoot")
        .ok()
        .filter(|root| !root.is_empty())
        .unwrap_or_else(|| "C:\\Windows".to_owned());
    let script: Vec<u8> = WINDOWS_CREDENTIAL_SCRIPT
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut command = Command::new(format!(
        "{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"
    ));
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
        ])
        .arg(base64::engine::general_purpose::STANDARD.encode(script))
        .env("AGENTHUB_CREDENTIAL_TARGET", format!("{service}/{account}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let failed = |detail: &dyn fmt::Display| format!("powershell terminó con {detail}");
    let mut child = command.spawn().map_err(|error| failed(&error))?;
    let reader = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).map(|_| bytes)
        })
    });
    let deadline = Instant::now() + POWERSHELL_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|error| failed(&error))? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(failed(&"ETIMEDOUT"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    match status.code() {
        Some(0) => {
            let bytes = reader
                .and_then(|handle| handle.join().ok())
                .and_then(Result::ok)
                .unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes);
            Ok(Some(Secret::new(
                text.strip_prefix('\u{feff}').unwrap_or(&text),
            )))
        }
        Some(2) => Ok(None),
        Some(code) => Err(failed(&code)),
        None => Err(failed(&status)),
    }
}

/// Milliseconds of a clock that only needs to move forward.
pub type Clock = Box<dyn Fn() -> u64 + Send + Sync>;

/// Turns `secret_refs` into values from the local stores, cached for a TTL.
pub struct SecretResolver {
    backends: BTreeMap<String, Box<dyn SecretBackend>>,
    ttl: Duration,
    clock: Clock,
    cache: Mutex<HashMap<String, (Secret, u64)>>,
}

impl Default for SecretResolver {
    fn default() -> Self {
        Self::new(vec![
            Box::new(KeychainBackend::native()),
            Box::new(EnvBackend::from_process()),
            Box::new(FileSecretBackend),
        ])
    }
}

impl SecretResolver {
    pub fn new(backends: Vec<Box<dyn SecretBackend>>) -> Self {
        Self {
            backends: backends
                .into_iter()
                .map(|backend| (backend.scheme().to_owned(), backend))
                .collect(),
            ttl: DEFAULT_TTL,
            clock: Box::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |elapsed| {
                        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                    })
            }),
            cache: Mutex::default(),
        }
    }

    pub fn with_ttl(mut self, ttl: Duration, clock: Clock) -> Self {
        self.ttl = ttl;
        self.clock = clock;
        self
    }

    pub fn resolve(&self, reference: &str, key: &str) -> Result<Secret, SecretError> {
        let parsed = parse_ref(reference, key)?;
        let Some(backend) = self.backends.get(&parsed.scheme) else {
            let schemes: Vec<&str> = self.backends.keys().map(String::as_str).collect();
            return Err(SecretError::new(
                SecretErrorKind::Ref,
                key,
                format!("{}://...", parsed.scheme),
                format!(
                    "no hay backend para el esquema '{}'. Este gateway resuelve: {}",
                    parsed.scheme,
                    schemes.join(", ")
                ),
            ));
        };
        let cache_key = parsed.text();
        let now = (self.clock)();
        if let Some((value, expires_at)) = self.cache().get(&cache_key)
            && *expires_at > now
        {
            return Ok(Secret::new(value.expose()));
        }
        let value = backend.get(&parsed)?;
        if value.expose().is_empty() {
            return Err(parsed.error(
                SecretErrorKind::Backend,
                format!("el backend '{}' devolvio un valor vacio", parsed.scheme),
            ));
        }
        let ttl = u64::try_from(self.ttl.as_millis()).unwrap_or(u64::MAX);
        let expires_at = (self.clock)().saturating_add(ttl);
        self.cache()
            .insert(cache_key, (Secret::new(value.expose()), expires_at));
        Ok(value)
    }

    /// Drops one cached reference, or all of them.
    pub fn invalidate(&self, reference: Option<&str>) {
        match reference {
            None => self.cache().clear(),
            Some(reference) => {
                if let Ok(parsed) = parse_ref(reference, "") {
                    self.cache().remove(&parsed.text());
                }
            }
        }
    }

    /// `{VARIABLE: reference}` to `{VARIABLE: value}` for a child environment.
    pub fn resolve_env<'a>(
        &self,
        mapping: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Vec<(String, Secret)>, SecretError> {
        mapping
            .into_iter()
            .map(|(name, reference)| {
                if !is_env_name(name) {
                    return Err(SecretError::new(
                        SecretErrorKind::Ref,
                        name,
                        "",
                        format!(
                            "'{name}' no es un nombre valido de variable de entorno de destino"
                        ),
                    ));
                }
                Ok((name.to_owned(), self.resolve(reference, name)?))
            })
            .collect()
    }

    /// `{Header: reference}` to `{Header: value}` for an HTTP upstream.
    pub fn resolve_headers<'a>(
        &self,
        mapping: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Vec<(String, Secret)>, SecretError> {
        mapping
            .into_iter()
            .map(|(name, reference)| {
                if !is_header_name(name) {
                    return Err(SecretError::new(
                        SecretErrorKind::Ref,
                        name,
                        "",
                        format!("'{name}' no es un nombre valido de encabezado HTTP de destino"),
                    ));
                }
                let value = self.resolve(reference, name)?;
                if value.expose().contains(['\r', '\n', '\0']) {
                    return Err(SecretError::new(
                        SecretErrorKind::Backend,
                        name,
                        "",
                        format!("el valor resuelto para el encabezado {name} tiene saltos de linea o bytes nulos y no puede viajar en un pedido HTTP"),
                    ));
                }
                Ok((name.to_owned(), value))
            })
            .collect()
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Secret, u64)>> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;
