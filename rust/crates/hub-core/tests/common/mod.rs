//! What the tests of this crate share.
#![allow(dead_code, clippy::unwrap_used, clippy::panic)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_core::assembly::{self, Absent, Here, Outside};
use hub_core::store::Store;
use hub_core::upstream::Upstream;
use hub_fleet::launch::Launcher;
use hub_js::{JsValue, parse};
use hub_memory::agents::runtime::{Process, Programs, Undelivered};
use hub_memory::ai::{AiConfig, Embeddings, Extracted, Extraction, Infer, PdfPage};
use hub_memory::connectors::http::{Web, WebAnswer, WebRequest};
use hub_memory::data::{js, object, string};
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::schedules::ports::Processes;
use hub_memory::service::{Config, Memory};
use hub_memory::stop::Arrival;
use hub_memory::{Cancel, Host, JobFailure, Reply};
use hub_store::snapshot::SnapshotOptions;
use regress::Regex;

pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new(name: &str) -> Self {
        let folder = format!("hub-core-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A list of steps: `[what, body, {as, save, archive}]`.
pub fn steps(name: &str) -> JsValue {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    parse(&std::fs::read_to_string(file.join(name)).unwrap()).unwrap()
}

pub fn item(value: &JsValue, index: usize) -> &JsValue {
    match value {
        JsValue::Array(items) => items.get(index).unwrap_or(&JsValue::Null),
        _ => &JsValue::Null,
    }
}

pub fn items(value: &JsValue) -> &[JsValue] {
    match value {
        JsValue::Array(items) => items,
        _ => &[],
    }
}

pub fn at(value: &JsValue, pointer: &str) -> String {
    let found = pointer
        .split('/')
        .skip(1)
        .fold(value, |value, key| match key.parse() {
            Ok(index) => item(value, index),
            Err(_) => value.get(key).unwrap_or(&JsValue::Null),
        });
    string(Some(found)).unwrap_or_default()
}

/// What `save` asks to keep of an answer, by its name.
pub fn saved(answer: &JsValue, more: &JsValue) -> Vec<(String, String)> {
    let Some(JsValue::Object(names)) = more.get("save") else {
        return Vec::new();
    };
    let pointer = |pointer| string(Some(pointer)).unwrap();
    let names = names.iter();
    let names = names.map(|(name, at_)| (name.to_string_lossy(), at(answer, &pointer(at_))));
    names.collect()
}

/// Without what is different in every run: the instants, and the ids and hashes by their order of
/// appearance when they are not `shared`.
pub fn plain(answers: impl IntoIterator<Item = String>, shared: bool) -> Vec<String> {
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?<time>\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z)",
            r"|(?<id>[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12})",
            // A batch of notices is named after its members, and they have identifiers of chance.
            r#"|(?<batch>(?<="(?:delivery_)?id":"|notice=)[0-9a-f]{8}-[0-9a-f]{4}-5[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12})"#,
            r"|(?<hash>\b[0-9a-f]{64}\b|(?<=guidance_version\W{1,5})[0-9a-f]{16})|(?<token>ahd_[\w-]{43}|(?<=code_challenge=)[\w-]{43}|(?<=\bstate\W{1,3})[\w-]{32}|eyJ[\w-]+\.[\w-]+\.[\w-]+)",
        ))
        .unwrap()
    });
    let mut known: HashMap<String, usize> = HashMap::new();
    let clean = |text: String| {
        let (mut clean, mut end) = (String::new(), 0);
        for found in VARIABLE.find_iter(&text) {
            if shared && !text[..found.start()].ends_with(r#""generated_at":""#) {
                continue;
            }
            clean.push_str(&text[end..found.start()]);
            end = found.end();
            if found.named_group("time").is_some() {
                clean.push_str("TIME");
                continue;
            }
            let next = known.len();
            let value = text[found.range()].to_owned();
            let number = known.entry(value).or_insert(next);
            clean.push_str(&format!("VALUE{number}"));
        }
        clean + &text[end..]
    };
    answers.into_iter().map(clean).collect()
}

/// Without models, programs nor network.
struct Nobody;

fn absent<T>() -> Result<T, ContractError> {
    Err(ContractError::new(503, "no está en las pruebas"))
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
    fn pdf_page<'a>(&'a self, _: Vec<u8>, _: u32, _: &'a Cancel) -> Reply<'a, PdfPage> {
        Box::pin(async { absent() })
    }
}

impl Web for Nobody {
    fn send(&self, _: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
}

impl Processes for Nobody {
    fn inspect(&self, _: u32) -> Reply<'_, Process, hub_memory::Error> {
        Box::pin(async { Ok(Process::Unknown) })
    }
    fn signal(&self, _: u32, _: bool, _: bool) {}
    fn holders<'a>(&'a self, _: &'a str) -> Reply<'a, Option<Vec<u32>>, hub_memory::Error> {
        Box::pin(async { Ok(None) })
    }
}

impl Programs for Nobody {
    fn queue<'a>(&'a self, _: &'a str, _: &'a str) -> Reply<'a, (), Undelivered> {
        Box::pin(async { Err(Undelivered::Failed) })
    }
    fn process(&self, _: u32) -> Reply<'_, Process> {
        Box::pin(async { Ok(Process::Unknown) })
    }
}

impl Engines for Nobody {
    fn model(&self, _: LocalModel) -> JsValue {
        object([("state", js("missing"))])
    }
    fn install(&self, _: LocalModel) -> Result<JsValue, ContractError> {
        absent()
    }
    fn cancel(&self, _: LocalModel) -> Reply<'_, JsValue> {
        Box::pin(async { absent() })
    }
    fn unload(&self, _: LocalModel) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn program<'a>(&'a self, _: Program, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { absent() })
    }
    fn test<'a>(&'a self, _: Program, _: &'a str, _: &'a str, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { absent() })
    }
    fn ollama<'a>(&'a self, _: &'a str, _: &'a Cancel) -> Reply<'a, Vec<OllamaModel>> {
        Box::pin(async { absent() })
    }
    fn preferred(&self) -> &'static str {
        "none"
    }
}

/// The memory of a hub whose folder is `folder`.
pub fn memory(folder: &Path, redirect_url: &str) -> impl FnOnce(&Store, Arc<Upstream>) -> Memory {
    let config = |store: &Store| Config {
        directory: folder.join("memory"),
        logs: folder.join("logs"),
        host: Host {
            version: "1.0.3".to_owned(),
            system: "SYSTEM".to_owned(),
            home: folder.to_owned(),
        },
        switches: Arc::new(store.clone()),
        google_redirect_url: redirect_url.to_owned(),
        snapshots: SnapshotOptions {
            hub_database: Some(folder.join("hub.db")),
            ..SnapshotOptions::default()
        },
        engines: Arc::new(Nobody),
        arrival: Arrival::default(),
    };
    move |store, upstream| {
        let outside = Outside {
            infer: Arc::new(Nobody),
            media: None,
            web: Arc::new(Nobody),
            programs: Arc::new(Nobody),
            processes: Arc::new(Nobody),
            catalog: Arc::new(Absent),
            launcher: Launcher {
                host: vec![
                    env!("CARGO_BIN_EXE_agenthub-core").into(),
                    "fleet-host".into(),
                ],
            },
            turns: vec![
                env!("CARGO_BIN_EXE_agenthub-core").into(),
                "cli-host".into(),
            ],
            readers: None,
        };
        let here = Here {
            hostname: "equipo".to_owned(),
            base_url: "http://127.0.0.1:1".to_owned(),
            origin: Arc::new(|| "http://127.0.0.1:1".to_owned()),
            program: "/none/agenthub-core".into(),
        };
        assembly::memory(config(store), outside, upstream, here)
    }
}
