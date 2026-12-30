//! What the tests of this crate share.
#![allow(dead_code, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hub_contracts::modules::ModuleId;
use hub_memory::ai::{AiConfig, Embeddings, Infer, PdfPage};
use hub_memory::log::Log;
use hub_memory::projects::deletion::Farewell;
use hub_memory::projects::operations::{Neighbors, Tracking};
use hub_memory::transcriptions::MediaIndex;
use hub_memory::{Cancel, Context, Error, Host, JobFailure, Reply, Signals, Switches, SystemClock};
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

/// The modules that are not here yet.
pub struct Nobody;

impl Farewell for Nobody {
    fn before(&self, _: &str) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn release(&self, _: &hub_store::Transaction<'_>, _: &str) -> Result<(), Error> {
        Ok(())
    }
}

impl MediaIndex for Nobody {
    fn rebuild<'a>(&'a self, _: &'a str) -> Reply<'a, usize> {
        Box::pin(async { Ok(0) })
    }
}

impl Tracking for Nobody {
    fn changed<'a>(&'a self, _: &'a str) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl Infer for Nobody {
    fn embed<'a>(
        &'a self,
        _: &'a AiConfig,
        _: Vec<String>,
        _: bool,
        _: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
    /// The image is the file with the number of the page after it.
    fn pdf_page<'a>(&'a self, file: Vec<u8>, page: u32, _: &'a Cancel) -> Reply<'a, PdfPage> {
        let image = [file, page.to_string().into_bytes()].concat();
        let page = PdfPage {
            image,
            page,
            pages: 3,
        };
        Box::pin(async { Ok(page) })
    }
}

pub fn neighbors(infer: Arc<dyn Infer>) -> Neighbors {
    Neighbors {
        farewell: Arc::new(Nobody),
        infer,
        media: Arc::new(Nobody),
        tracking: Arc::new(Nobody),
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
