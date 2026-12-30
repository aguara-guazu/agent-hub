//! The files of the console, listed when the server starts: nothing else of the disk is served.

use std::collections::HashMap;
use std::path::{self, PathBuf};
use std::time::UNIX_EPOCH;

use hyper::StatusCode;
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH};

use super::Reply;
use super::body::Out;
use super::routing::Path;

const INDEX: &str = "/index.html";

pub struct Console(HashMap<String, PathBuf>);

fn media_type(path: &path::Path) -> &'static str {
    let extension = path.extension().and_then(|extension| extension.to_str());
    match extension.unwrap_or_default().to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "webmanifest" => "application/manifest+json; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/vnd.microsoft.icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

fn add(
    files: &mut HashMap<String, PathBuf>,
    folder: &path::Path,
    prefix: &str,
) -> std::io::Result<()> {
    for entry in folder.read_dir()? {
        let entry = entry?;
        let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            add(files, &entry.path(), &name)?;
        } else if kind.is_file() {
            files.insert(name, entry.path());
        }
    }
    Ok(())
}

impl Console {
    pub fn new(folder: &path::Path) -> std::io::Result<Self> {
        let mut files = HashMap::new();
        add(&mut files, folder, "")?;
        Ok(Self(files))
    }

    /// The file of `path`, or the page of the console, that has its own addresses.
    pub async fn answer(&self, path: &Path, headers: &HeaderMap) -> Option<Reply> {
        let file = self.0.get(&path.decoded()).or_else(|| self.0.get(INDEX))?;
        let details = tokio::fs::metadata(file).await.ok()?;
        let changed = details.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        let tag = format!(
            "W/\"{:x}-{:x}\"",
            details.len(),
            (changed.as_micros() + 500) / 1000
        );
        let known = headers.get(IF_NONE_MATCH);
        let known = known.and_then(|known| known.to_str().ok());
        let same = known.is_some_and(|known| known.split(',').any(|one| one.trim() == tag));
        let mut reply = match same {
            true => Reply::new(Out::empty()),
            false => Reply::new(Out::file(file).await.ok()?),
        };
        if same {
            *reply.status_mut() = StatusCode::NOT_MODIFIED;
        } else {
            let kind = HeaderValue::from_static(media_type(file));
            reply.headers_mut().insert(CONTENT_TYPE, kind);
        }
        let headers = reply.headers_mut();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=0"));
        headers.insert(ETAG, HeaderValue::from_str(&tag).ok()?);
        Some(reply)
    }
}
