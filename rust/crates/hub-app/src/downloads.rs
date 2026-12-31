//! Files that the person keeps: where, and their contents from the core without going through the
//! page. The place that the person chose only changes when its contents are whole.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use tokio::io::AsyncWriteExt as _;

/// The places that the person chose and nothing was written to yet.
#[derive(Default)]
pub struct Places(Mutex<HashMap<String, PathBuf>>);

impl Places {
    pub fn keep(&self, place: PathBuf) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let mut places = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        places.insert(id.clone(), place);
        id
    }

    pub fn take(&self, id: &str) -> Option<PathBuf> {
        let mut places = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        places.remove(id)
    }
}

/// A file that is being written, in a folder of its own that leaves with it: next to its place it
/// could step on another one, and macOS may ask the person about that folder.
pub struct Part {
    folder: PathBuf,
    file: PathBuf,
    place: PathBuf,
}

impl Part {
    pub fn new(place: PathBuf) -> io::Result<Self> {
        let folder = std::env::temp_dir().join(format!("agent-hub-{}", uuid::Uuid::new_v4()));
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&folder)?;
        #[cfg(windows)]
        std::fs::create_dir(&folder)?;
        Ok(Self {
            file: folder.join("download"),
            folder,
            place,
        })
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    #[cfg(not(windows))]
    pub fn place(&self) -> &Path {
        &self.place
    }

    /// Puts it in its place, over what is there.
    pub fn keep(&self) -> io::Result<()> {
        match std::fs::rename(&self.file, &self.place) {
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {}
            renamed => return renamed,
        }
        let beside = format!(".agent-hub-{}.part", uuid::Uuid::new_v4());
        let beside = self.place.with_file_name(beside);
        let kept =
            std::fs::copy(&self.file, &beside).and_then(|_| std::fs::rename(&beside, &self.place));
        if kept.is_err() {
            let _ = std::fs::remove_file(&beside);
        }
        kept
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// `None` when the person does not want to.
pub async fn choose(app: &tauri::AppHandle, name: &str) -> Option<PathBuf> {
    let (answer, answered) = tokio::sync::oneshot::channel();
    let name = name.to_owned();
    let shown = app.run_on_main_thread(move || {
        let asked = rfd::AsyncFileDialog::new().set_file_name(name).save_file();
        tauri::async_runtime::spawn(async move {
            let _ = answer.send(asked.await);
        });
    });
    shown.ok()?;
    let chosen = answered.await.ok()??;
    Some(chosen.path().to_owned())
}

/// [`choose`] from the main thread, which waits.
#[cfg(not(windows))]
pub fn choose_now(name: &str) -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(place) = crate::probe::saved() {
        // The person of a test declines the file of this name.
        return (name != "rechazado.txt").then_some(place);
    }
    rfd::FileDialog::new().set_file_name(name).save_file()
}

/// The answer of the core to `place`.
pub async fn write(url: String, token: &str, place: PathBuf) -> Result<(), String> {
    let client = hub_desktop::http::client()?;
    let failed = |error: reqwest::Error| hub_desktop::http::failure(&error);
    let mut response = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(failed)?;
    if !response.status().is_success() {
        let status = response.status().to_string();
        let told = response.text().await.unwrap_or_default();
        let told = hub_js::parse(&told).ok();
        let told = told.as_ref().and_then(|told| told.get("detail"));
        return Err(match told {
            Some(hub_js::JsValue::String(detail)) => detail.to_string_lossy(),
            _ => status,
        });
    }
    let told = |error: io::Error| error.to_string();
    let part = Part::new(place).map_err(told)?;
    let mut file = tokio::fs::File::create(part.file()).await.map_err(told)?;
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        file.write_all(&chunk).await.map_err(told)?;
    }
    file.sync_all().await.map_err(told)?;
    drop(file);
    tokio::task::spawn_blocking(move || part.keep())
        .await
        .map_err(|error| error.to_string())?
        .map_err(told)
}
