//! The folder of one run, which goes with it.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// A run ends much sooner: what is older was left by a hub that did not end in order.
const FORGOTTEN: Duration = Duration::from_secs(3600);

pub struct Folder(Option<PathBuf>);

fn create(path: &Path, recursive: bool) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// A folder of the person who runs the hub, with the ones above it.
pub fn private(path: &Path) -> std::io::Result<()> {
    create(path, true)
}

impl Folder {
    pub fn new(root: &Path) -> std::io::Result<Self> {
        private(root)?;
        let path = root.join(format!("run-{}", hub_memory::data::new_id()));
        create(&path, false)?;
        Ok(Self(Some(path)))
    }

    pub fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or(Path::new(""))
    }

    /// Windows can keep it for a moment after the program that used it ends.
    pub async fn remove(mut self) {
        let Some(path) = self.0.take() else { return };
        let tries = if cfg!(windows) { 11 } else { 1 };
        for left in (0..tries).rev() {
            if std::fs::remove_dir_all(&path).is_ok() || left == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Removes the ones that nobody uses.
pub fn sweep(root: &Path) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let own = entry.file_name().to_string_lossy().starts_with("run-");
        // A link is not followed.
        let data = entry.metadata().ok().filter(|data| own && data.is_dir());
        let age = data
            .and_then(|data| data.modified().ok())
            .and_then(|changed| changed.elapsed().ok());
        if age.is_some_and(|age| age > FORGOTTEN) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
