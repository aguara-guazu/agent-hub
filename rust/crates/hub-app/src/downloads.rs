//! Files that the person keeps: where, and their contents from the core without going through the
//! page.

use std::collections::HashMap;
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

/// The answer of the core to `place`, which only changes when it is whole.
pub async fn write(url: String, token: &str, place: &Path) -> Result<(), String> {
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
    let mut name = place.file_name().unwrap_or_default().to_owned();
    name.push(".part");
    let part = place.with_file_name(name);
    let written = async {
        let told = |error: std::io::Error| error.to_string();
        let mut file = tokio::fs::File::create(&part).await.map_err(told)?;
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            file.write_all(&chunk).await.map_err(told)?;
        }
        file.sync_all().await.map_err(told)?;
        drop(file);
        tokio::fs::rename(&part, place).await.map_err(told)
    };
    let written = written.await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
    }
    written
}
