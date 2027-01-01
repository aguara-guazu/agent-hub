//! The download of a model in ranges. What arrived stays for the next attempt.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hub_gateway::platform::rename_retry;
use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::{Client, StatusCode};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::time::timeout;

use crate::assets::Asset;
use crate::profile::{File, Profile};

const PIECE: u64 = 8 * 1024 * 1024;
/// Of a whole piece.
const REQUEST: Duration = Duration::from_secs(180);
pub const STALL: Duration = Duration::from_secs(90);
pub const STALLED: &str =
    "La descarga no avanzó durante 90 segundos. Revisá la conexión y reintentá.";
pub const UNREACHED: &str = "No se pudo descargar. Revisá la conexión y reintentá.";
const INCOMPLETE: &str = "El modelo local está incompleto. Reintentá su descarga desde Ajustes.";

/// How much of a file is here.
#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    pub file: String,
    pub loaded: u64,
    pub total: u64,
}

pub type Tell<'a> = &'a (dyn Fn(Progress) + Send + Sync);

pub struct Source {
    /// It follows redirects.
    pub client: Client,
    pub mirror: Option<Mirror>,
}

/// Instead of the servers that publish the files, and of what they publish.
pub struct Mirror {
    pub origin: String,
    pub model: &'static [File],
    pub assets: &'static [Asset],
}

pub const HUGGING_FACE: &str = "https://huggingface.co";

impl Source {
    pub fn origin<'a>(&'a self, published: &'a str) -> &'a str {
        let mirror = self.mirror.as_ref();
        mirror.map_or(published, |mirror| &mirror.origin)
    }

    pub fn files(&self, profile: Profile) -> Vec<&'static File> {
        match &self.mirror {
            Some(mirror) => mirror.model.iter().collect(),
            None => profile.files().collect(),
        }
    }

    fn companions(&self, profile: Profile) -> &'static [File] {
        match self.mirror {
            Some(_) => &[],
            None => profile.companions(),
        }
    }
}

async fn apart<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, String> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done.map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// The SHA-256 of a file in hexadecimal.
pub async fn digest(path: &Path) -> Result<String, String> {
    let path = path.to_owned();
    apart(move || {
        let mut file = std::fs::File::open(path)?;
        let (mut hash, mut piece) = (Sha256::new(), vec![0; 1 << 20]);
        loop {
            match file.read(&mut piece)? {
                0 => return Ok(hex::encode(hash.finalize())),
                read => hash.update(piece.get(..read).unwrap_or_default()),
            }
        }
    })
    .await
}

pub async fn place(from: PathBuf, to: PathBuf) -> Result<(), String> {
    apart(move || rename_retry(&from, &to)).await
}

pub async fn size(path: &Path) -> Option<u64> {
    let metadata = tokio::fs::metadata(path).await;
    metadata.ok().map(|metadata| metadata.len())
}

/// Whether every file has the size it must have.
pub async fn check(source: &Source, profile: Profile, cache: &Path) -> Result<(), String> {
    let folder = profile.folder(cache);
    for file in source.files(profile) {
        if size(&folder.join(file.name)).await != Some(file.bytes) {
            return Err(INCOMPLETE.to_owned());
        }
    }
    Ok(())
}

/// Leaves every file of the model in its place, and verified.
pub async fn fetch(
    source: &Source,
    profile: Profile,
    cache: &Path,
    tell: Tell<'_>,
) -> Result<(), String> {
    let folder = profile.folder(cache);
    let files = source.files(profile).into_iter();
    for file in files.chain(source.companions(profile)) {
        let path = folder.join(file.name);
        let here = size(&path).await.unwrap_or_default();
        if here == file.bytes && digest(&path).await? == file.sha256 {
            continue;
        }
        let mut partial = path.clone().into_os_string();
        partial.push(format!(".part-{}", profile.name()));
        let partial = PathBuf::from(partial);
        let written = |error: std::io::Error| error.to_string();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(written)?;
        }
        if here > 0 && here < file.bytes && size(&partial).await.is_none() {
            tokio::fs::copy(&path, &partial).await.map_err(written)?;
        }
        if size(&partial).await.is_some_and(|size| size > file.bytes) {
            tokio::fs::remove_file(&partial).await.map_err(written)?;
        }
        let model = profile.model();
        let url = format!(
            "{}/{}/resolve/{}/{}",
            source.origin(HUGGING_FACE),
            model.repository,
            model.revision,
            file.name
        );
        pieces(&source.client, &url, file, &partial, tell).await?;
        if digest(&partial).await? != file.sha256 {
            tokio::fs::remove_file(&partial).await.map_err(written)?;
            // A shorter file is taken as the start of the next download: this one was not.
            if here > 0 && here < file.bytes {
                tokio::fs::remove_file(&path).await.map_err(written)?;
            }
            let message =
                "La descarga del modelo no coincide con su huella. Reintentá desde Ajustes.";
            return Err(message.to_owned());
        }
        // It stays when it cannot be moved: the next attempt only moves it.
        place(partial, path).await?;
    }
    Ok(())
}

/// Completes `partial` from where it is.
async fn pieces(
    client: &Client,
    url: &str,
    file: &File,
    partial: &Path,
    tell: Tell<'_>,
) -> Result<(), String> {
    let mut options = tokio::fs::OpenOptions::new();
    let output = options.create(true).append(true).open(partial).await;
    let mut output = output.map_err(|error| error.to_string())?;
    let mut offset = size(partial).await.unwrap_or_default();
    while offset < file.bytes {
        let end = (offset + PIECE).min(file.bytes) - 1;
        let asked = client.get(url).timeout(REQUEST);
        let asked = asked.header(RANGE, format!("bytes={offset}-{end}")).send();
        let answer = timeout(STALL, asked).await.map_err(|_| STALLED)?;
        let mut answer = answer.map_err(|_| UNREACHED)?;
        let range = format!("bytes {offset}-{end}/{}", file.bytes);
        let told = answer.headers().get(CONTENT_RANGE);
        if answer.status() != StatusCode::PARTIAL_CONTENT
            || told.is_none_or(|told| told.as_bytes() != range.as_bytes())
        {
            let message =
                "El servidor no pudo reanudar la descarga del modelo. Reintentá desde Ajustes.";
            return Err(message.to_owned());
        }
        let before = offset;
        loop {
            let piece = timeout(STALL, answer.chunk()).await.map_err(|_| STALLED)?;
            let Some(piece) = piece.map_err(|_| UNREACHED)? else {
                break;
            };
            offset += piece.len() as u64;
            if offset > end + 1 {
                return Err("El servidor devolvió una descarga de tamaño inesperado".to_owned());
            }
            let write = async {
                output.write_all(&piece).await?;
                output.flush().await
            };
            write.await.map_err(|error| error.to_string())?;
            tell(Progress {
                file: file.name.to_owned(),
                loaded: offset,
                total: file.bytes,
            });
        }
        if offset == before {
            return Err("La descarga no avanzó. Reintentá desde Ajustes.".to_owned());
        }
    }
    Ok(())
}
