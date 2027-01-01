//! A synthetic installation of macOS: the installed bundle, its stage, the copy of the runtime and
//! the state folder with the journal.

use std::fs;
use std::path::{Path, PathBuf};

use hub_desktop::update::contract::{
    Downloaded, Identity, Installed, Paths, Phase, Transaction, TrustAuth,
};
use hub_desktop::update::journal;

use super::common::Scratch;

pub const ID: &str = "lq3x9-0a1b2c3d";

pub struct Install {
    pub root: Scratch,
    pub state_dir: String,
    pub update_dir: PathBuf,
    pub installed: PathBuf,
    pub incoming: PathBuf,
    pub runtime: PathBuf,
    pub from: String,
    pub to: String,
}

pub fn bundle(path: &Path, version: &str) {
    fs::create_dir_all(path.join("Contents/MacOS")).unwrap();
    fs::create_dir_all(path.join("Contents/Resources/bin")).unwrap();
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"#
    );
    fs::write(path.join("Contents/Info.plist"), plist).unwrap();
}

impl Install {
    pub fn new(from: &str, to: &str) -> Self {
        let root = Scratch::new();
        let state = root.0.join("state");
        let update_dir = state.join("update");
        let installed = root.0.join("apps/Hub.app");
        let incoming = root.0.join(format!("apps/Hub.app.incoming-{ID}"));
        let runtime = state.join("runtime/versions").join(from).join("Hub.app");
        fs::create_dir_all(&update_dir).unwrap();
        fs::create_dir_all(root.0.join("apps")).unwrap();
        bundle(&runtime, from);
        Self {
            state_dir: state.to_str().unwrap().to_owned(),
            update_dir,
            installed,
            incoming,
            runtime,
            from: from.to_owned(),
            to: to.to_owned(),
            root,
        }
    }

    pub fn transaction(&self, phase: Phase, old_app: Identity) -> Transaction {
        let text = |path: &Path| path.to_str().unwrap().to_owned();
        Transaction {
            id: ID.to_owned(),
            phase,
            from: Installed {
                version: self.from.clone(),
                digest: "a".repeat(64),
            },
            to: Downloaded {
                version: self.to.clone(),
                digest: "b".repeat(64),
                size: 9,
                auth: TrustAuth::IntegrityOnly,
            },
            paths: Paths {
                installed: text(&self.installed),
                incoming: text(&self.incoming),
                runtime_old: text(&self.runtime),
            },
            old_app,
            new_app: None,
            watchdog: None,
            next_trust: None,
            updated_at: "2026-01-01T00:00:00.000Z".to_owned(),
        }
    }

    pub fn write(&self, transaction: &Transaction) {
        let file = journal::journal_file(&self.update_dir);
        journal::write_json_durable(&file, &transaction.to_js()).unwrap();
    }

    /// Every entry under the root with its contents, without what depends on the clock or the side.
    pub fn snapshot(&self) -> Vec<String> {
        let root = self.root.0.to_str().unwrap();
        let mut found = Vec::new();
        let mut folders = vec![self.root.0.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                // 1.0.3 does not take it to cancel an exchange.
                if path.ends_with("swap-back.lock") {
                    continue;
                }
                let held = if path.is_dir() {
                    folders.push(path.clone());
                    String::new()
                } else {
                    String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned()
                };
                let name = path.to_str().unwrap();
                found.push(steady(&format!("{name} {held}"), root));
            }
        }
        found.sort();
        found
    }
}

/// The root of the side and the times of the journal and the markers, replaced.
pub fn steady(text: &str, root: &str) -> String {
    let mut text = text.replace(root, "<root>");
    for key in ["\"updated_at\":\"", "\"requested_at\":\"", "\"at\":\""] {
        let mut from = 0;
        while let Some(found) = text[from..].find(key) {
            let start = from + found + key.len();
            let end = text[start..]
                .find('"')
                .map_or(text.len(), |end| start + end);
            text.replace_range(start..end, "*");
            from = start;
        }
    }
    text
}
