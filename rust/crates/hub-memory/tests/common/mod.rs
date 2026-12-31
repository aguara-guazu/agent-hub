//! What the tests of this crate share.
#![allow(dead_code, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use hub_contracts::modules::ModuleId;
use hub_js::JsValue;
use hub_memory::ai::{AiConfig, Embeddings, Extracted, Extraction, Infer, PdfPage};
use hub_memory::connectors::http::{Web, WebAnswer, WebRequest};
use hub_memory::log::Log;
use hub_memory::projects::deletion::Farewell;
use hub_memory::projects::operations::{Neighbors, Tracking};
use hub_memory::projects::tasks::jira::{Jira, JiraPages, JiraReader, JiraRequest};
use hub_memory::schedules::Agenda;
use hub_memory::sharing::{Claim, Forum, Shift, Turn};
use hub_memory::transcriptions::MediaIndex;
use hub_memory::{
    AgentContext, Cancel, Context, Error, Host, JobFailure, Reply, Signals, Switches, SystemClock,
};
use hub_store::vault::Vault;
use hub_store::{Database, DatabaseOptions, Transaction};

/// A folder as it is written inside a JSON text.
pub fn in_json(path: &Path) -> String {
    let text = serde_json::Value::from(path.to_str().unwrap()).to_string();
    text[1..text.len() - 1].to_owned()
}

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
    fn capabilities(&self, _: &Transaction<'_>) -> Result<JsValue, Error> {
        Ok(JsValue::Object(Vec::new()))
    }
}

impl Agenda for Nobody {
    fn attention(&self, _: &Transaction<'_>, _: Option<&str>) -> Result<Option<JsValue>, Error> {
        Ok(None)
    }
}

impl Forum for Nobody {
    fn open(&self) -> bool {
        true
    }
    fn tell<'a>(&'a self, _: &'a str, _: String, _: &'a AgentContext) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl Shift for Nobody {
    fn turn<'a>(&'a self, _: &'a str, _: &'a AiConfig) -> Reply<'a, Turn> {
        Box::pin(async { Ok(Turn::Ours(Vec::new())) })
    }
    fn publish(&self, _: Vec<Claim>) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl JiraReader for Nobody {
    fn read<'a>(&'a self, _: JiraRequest, _: &'a dyn JiraPages) -> Reply<'a, (), JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
}

impl Web for Nobody {
    fn send(&self, _: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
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
    fn extract<'a>(
        &'a self,
        _: &'a AiConfig,
        _: &'a Extraction,
        _: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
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
        agenda: Arc::new(Nobody),
        forum: Arc::new(Nobody),
        shift: Arc::new(Nobody),
        jira: Jira {
            web: Arc::new(Nobody),
            reader: Arc::new(Nobody),
        },
    }
}

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

pub fn repository() -> PathBuf {
    PathBuf::from(env!("AGENTHUB_REFERENCE"))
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

/// xorshift64*: the cases are the same in every run. The seed cannot be zero.
pub struct Dice(pub u64);

impl Dice {
    pub fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % sides
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.roll(items.len())]
    }

    pub fn text(&mut self, pieces: &[&str], most: usize, between: &str) -> String {
        let length = self.roll(most) + 1;
        let pieces: Vec<&str> = (0..length).map(|_| self.pick(pieces)).collect();
        pieces.join(between)
    }
}

/// What a program of `fixtures` writes. The folder it works in is removed once it ended: Windows
/// does not remove a file that is open.
pub fn reference(program: &str, arguments: &[&Path]) -> Vec<u8> {
    let scratch = std::env::temp_dir().join(format!("hub-reference-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&scratch).unwrap();
    let mut node = Command::new("node");
    for variable in ["TMPDIR", "TEMP", "TMP"] {
        node.env(variable, &scratch);
    }
    let output = node
        .arg(fixtures().join(program))
        .args(arguments)
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    std::fs::remove_dir_all(scratch).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    output.stdout
}
