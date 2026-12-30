//! What the tests of this crate share.
#![allow(dead_code, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hub_contracts::modules::ModuleId;
use hub_memory::log::Log;
use hub_memory::{Context, Host, Signals, Switches, SystemClock};
use hub_store::vault::Vault;
use hub_store::{Database, DatabaseOptions};

pub struct AllOn;

impl Switches for AllOn {
    fn enabled(&self, _: ModuleId) -> bool {
        true
    }
    fn collaboration(&self) -> bool {
        true
    }
}

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

pub fn repository() -> PathBuf {
    fixtures().join("../../../../..")
}

pub fn context(memory: &Path, switches: Arc<dyn Switches>, signals: Arc<dyn Signals>) -> Context {
    let file = memory.join("memory-v1.sqlite");
    Context {
        db: Database::open(&file, DatabaseOptions::default()).unwrap(),
        directory: memory.to_owned(),
        vault: Arc::new(Vault::new(memory)),
        clock: Arc::new(SystemClock),
        signals,
        switches,
        host: Arc::new(Host {
            version: "1.0.3".to_owned(),
            system: "synthetic 1.0 (test)".to_owned(),
            home: "/synthetic/home".into(),
        }),
        log: Arc::new(Log::new(&memory.join("logs/hub.log"))),
    }
}
