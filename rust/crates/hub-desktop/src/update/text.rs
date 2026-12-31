//! The `updater` texts of `i18n.ts`, in the two languages of the app.

/// The language of what the person reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Es,
    En,
}

impl Language {
    /// `resolveLanguage`: the fixed preference, or the base of the locale of the system when it is
    /// `en`; `es` for any other.
    pub fn resolve(preference: &str, system_locale: Option<&str>) -> Self {
        let chosen = match preference {
            "es" | "en" => Some(preference.to_owned()),
            _ => system_locale.map(|locale| {
                let locale = locale.to_lowercase();
                locale.split(['-', '_']).next().unwrap_or("").to_owned()
            }),
        };
        if chosen.as_deref() == Some("en") {
            Self::En
        } else {
            Self::Es
        }
    }
}

/// Why a step of the updater failed, worded when it is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    GithubHttp(u16),
    GithubInvalid,
    GithubUnreachable,
    DownloadHttp(u16),
    BadRange,
    Incomplete,
    TooSmall(u64),
    HashMismatch,
    Stalled,
    TimedOut,
    CheckFailed,
    UntrustedUrl(String),
    VersionInvalid(String),
    SizeMissing,
    StateCorrupt,
    TrustInvalid,
    TooManyRedirects,
    ManifestInvalid,
    ManifestMissing,
    SignatureInvalid,
    DigestMissing,
    BundleMismatch,
    VersionMismatch,
    CodesignInvalid,
    ArchMismatch,
    HelperInvalid,
    /// A failure of the system or of the network, in its own words.
    Other(String),
}

impl Message {
    pub fn text(&self, language: Language) -> String {
        let (es, en): (&str, &str) = match self {
            Self::GithubHttp(_) => (
                "GitHub no pudo consultar las actualizaciones (HTTP {}).",
                "GitHub could not check for updates (HTTP {}).",
            ),
            Self::GithubInvalid => (
                "GitHub devolvió información de versión inválida.",
                "GitHub returned invalid version information.",
            ),
            Self::GithubUnreachable => (
                "No se pudo consultar GitHub. Revisá la conexión y volvé a intentar.",
                "Could not reach GitHub. Check your connection and try again.",
            ),
            Self::DownloadHttp(_) => (
                "La descarga falló con HTTP {}.",
                "The download failed with HTTP {}.",
            ),
            Self::BadRange => (
                "El servidor devolvió un rango de descarga inválido.",
                "The server returned an invalid download range.",
            ),
            Self::Incomplete => (
                "La descarga quedó incompleta. Volvé a intentar.",
                "The download is incomplete. Try again.",
            ),
            Self::TooSmall(_) => (
                "El archivo descargado pesa {} bytes; no parece un instalador.",
                "The downloaded file is {} bytes and does not look like an installer.",
            ),
            Self::HashMismatch => (
                "La descarga no coincide con el SHA-256 publicado.",
                "The download does not match the published SHA-256.",
            ),
            Self::Stalled => (
                "La descarga se detuvo por falta de datos. Se reintentará automáticamente.",
                "The download stalled with no data. It will retry automatically.",
            ),
            Self::TimedOut => (
                "La descarga superó el tiempo máximo. Se reintentará automáticamente.",
                "The download took too long. It will retry automatically.",
            ),
            Self::CheckFailed => (
                "No se pudo buscar la actualización.",
                "Could not check for updates.",
            ),
            Self::UntrustedUrl(_) => (
                "La descarga apunta a un origen no permitido ({}).",
                "The download points to a disallowed origin ({}).",
            ),
            Self::VersionInvalid(_) => (
                "La versión «{}» no es un SemVer válido.",
                "Version \"{}\" is not valid SemVer.",
            ),
            Self::SizeMissing => (
                "La release no publica el tamaño del archivo para verificar la descarga.",
                "The release does not publish the file size to verify the download.",
            ),
            Self::StateCorrupt => (
                "El estado de las actualizaciones está dañado; no se actualiza hasta revisarlo.",
                "The update state is damaged; updates are paused until it is reviewed.",
            ),
            Self::TrustInvalid => (
                "El conjunto de claves de actualización de esta instalación no es válido.",
                "This installation's update key set is not valid.",
            ),
            Self::TooManyRedirects => (
                "La descarga tuvo demasiadas redirecciones.",
                "The download had too many redirects.",
            ),
            Self::ManifestInvalid => (
                "El manifiesto de la actualización no es válido.",
                "The update manifest is not valid.",
            ),
            Self::ManifestMissing => (
                "La release no incluye el manifiesto firmado de la actualización.",
                "The release does not include the signed update manifest.",
            ),
            Self::SignatureInvalid => (
                "La firma del manifiesto de la actualización no es válida.",
                "The update manifest signature is not valid.",
            ),
            Self::DigestMissing => (
                "La release no publica un SHA-256 para verificar la descarga.",
                "The release does not publish a SHA-256 to verify the download.",
            ),
            Self::BundleMismatch => (
                "La aplicación descargada no es Agent Hub.",
                "The downloaded application is not Agent Hub.",
            ),
            Self::VersionMismatch => (
                "La versión de la aplicación descargada no coincide con la release.",
                "The downloaded application version does not match the release.",
            ),
            Self::CodesignInvalid => (
                "La firma de la aplicación descargada no es coherente.",
                "The downloaded application signature is not consistent.",
            ),
            Self::ArchMismatch => (
                "La aplicación descargada no es para la arquitectura de este equipo.",
                "The downloaded application is not for this machine's architecture.",
            ),
            Self::HelperInvalid => (
                "No se puede aplicar la actualización: falta el instalador atómico o no es válido.",
                "The update cannot be applied: the atomic installer is missing or invalid.",
            ),
            Self::Other(message) => return message.clone(),
        };
        let template = match language {
            Language::Es => es,
            Language::En => en,
        };
        match self {
            Self::GithubHttp(status) | Self::DownloadHttp(status) => {
                template.replacen("{}", &status.to_string(), 1)
            }
            Self::TooSmall(bytes) => template.replacen("{}", &bytes.to_string(), 1),
            Self::UntrustedUrl(value) | Self::VersionInvalid(value) => {
                template.replacen("{}", value, 1)
            }
            _ => template.to_owned(),
        }
    }
}

impl From<std::io::Error> for Message {
    fn from(error: std::io::Error) -> Self {
        Self::Other(error.to_string())
    }
}
