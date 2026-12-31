//! What the real models find in files of every kind, against 1.0.3 with the same models. It
//! downloads more than one GB when `AGENTHUB_REAL_MODELS` has none of them.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stdout)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use hub_infer::Local;
use hub_infer::download::Source;
use hub_infer::model::Shared;
use hub_infer::worker::Program;
use hub_js::JsValue;
use hub_memory::ai::{AiConfig, Infer as _};
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines as _, LocalModel};
use hub_memory::transcriptions::analysis::{MediaFile, MediaPart, Reader};
use hub_memory::transcriptions::runtime::{Diarization, MediaEngines as _};
use hub_memory::transcriptions::settings::MediaSettings;
use hub_memory::{JobFailure, JobRun, Reply};
use serde_json::Value;

const MODELS: [LocalModel; 7] = [
    LocalModel::Embeddings,
    LocalModel::Vision,
    LocalModel::Audio,
    LocalModel::Speech,
    LocalModel::Ocr,
    LocalModel::Decoder,
    LocalModel::Diarization,
];

struct Quiet(Cancel);

impl JobRun for Quiet {
    fn progress(&self, _: JsValue) -> Reply<'_, (), JobFailure> {
        Box::pin(async { Ok(()) })
    }

    fn cancel(&self) -> &Cancel {
        &self.0
    }

    fn check(&self) -> Result<(), JobFailure> {
        Ok(())
    }
}

fn reference(mode: &str, memory: &Path, folder: &Path) {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let run = Command::new("node")
        .arg(manifest.join("tests/fixtures/real-models.mjs"))
        .args([mode.as_ref(), memory, folder])
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .status();
    assert!(run.unwrap().success(), "{mode}");
}

async fn install(local: &Local) {
    for model in MODELS {
        local.install(model).unwrap();
    }
    for model in MODELS {
        loop {
            let status = local.model(model).to_serde();
            match status["state"].as_str() {
                Some("ready") => break,
                Some("downloading") => tokio::time::sleep(Duration::from_millis(500)).await,
                _ => panic!("{model:?}: {status}"),
            }
        }
    }
}

/// The letters that change from one text to the other.
fn distance(one: &str, other: &str) -> usize {
    let other: Vec<char> = other.chars().collect();
    let mut row: Vec<usize> = (0..=other.len()).collect();
    for (line, letter) in one.chars().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], line + 1);
        for (column, against) in other.iter().enumerate() {
            let changed = corner + usize::from(letter != *against);
            corner = row[column + 1];
            row[column + 1] = changed.min(corner + 1).min(row[column] + 1);
        }
    }
    row[other.len()]
}

fn numbers(value: &Value) -> Vec<f64> {
    let list = value.as_array().unwrap();
    list.iter().map(|one| one.as_f64().unwrap()).collect()
}

/// What is compared, and what was found different.
#[derive(Default)]
struct Compared {
    wrong: Vec<String>,
}

impl Compared {
    fn check(&mut self, right: bool, what: String) {
        println!("{} {what}", if right { "  " } else { "!!" });
        if !right {
            self.wrong.push(what);
        }
    }

    fn vector(&mut self, what: &str, ours: &[f64], theirs: &Value) {
        self.alike(what, ours, theirs, 0.9999);
    }

    fn alike(&mut self, what: &str, ours: &[f64], theirs: &Value, least: f64) {
        let theirs = numbers(theirs);
        let dot = |one: &[f64], other: &[f64]| -> f64 {
            one.iter().zip(other).map(|(one, other)| one * other).sum()
        };
        let cosine = dot(ours, &theirs) / (dot(ours, ours) * dot(&theirs, &theirs)).sqrt();
        let apart = ours
            .iter()
            .zip(&theirs)
            .map(|(one, other)| (one - other).abs());
        let apart = apart.fold(0.0, f64::max);
        let right = ours.len() == theirs.len() && cosine > least;
        self.check(
            right,
            format!("{what}: cosine {cosine:.9}, apart {apart:.1e}"),
        );
    }

    fn near(&mut self, what: &str, ours: &[f64], theirs: &[f64], most: f64) {
        let apart = ours
            .iter()
            .zip(theirs)
            .map(|(one, other)| (one - other).abs());
        let apart = apart.fold(0.0, f64::max);
        let right = ours.len() == theirs.len() && apart <= most;
        let (one, other) = (ours.len(), theirs.len());
        self.check(
            right,
            format!("{what}: {one} and {other} numbers, apart {apart:.1e}"),
        );
    }

    /// `most` is how many letters of each hundred may change.
    fn text(&mut self, what: &str, ours: &str, theirs: &str, most: usize) {
        let changed = distance(ours, theirs);
        let length = theirs.chars().count();
        let right = changed * 100 <= most.saturating_mul(length);
        self.check(right, format!("{what}: {changed} of {length} letters"));
        if changed > 0 {
            println!("   ours   {ours:?}\n   theirs {theirs:?}");
        }
    }

    fn file(&mut self, name: &str, ours: &[MediaPart], theirs: &Value) {
        let theirs = theirs["parts"].as_array().unwrap();
        // Without letters, what is read is an invention of the engine.
        let ocr = if name.starts_with("scene") {
            usize::MAX
        } else {
            3
        };
        for (kind, most) in [("pdf_text", 0), ("ocr", ocr), ("transcription", 3)] {
            let said =
                |parts: &mut dyn Iterator<Item = String>| parts.collect::<Vec<_>>().join("\n");
            let is = |part: &&MediaPart| part.metadata.string("generated").as_deref() == Some(kind);
            let mine = said(
                &mut ours
                    .iter()
                    .filter(is)
                    .map(|part| part.text.to_string_lossy()),
            );
            let is = |part: &&Value| part["metadata"]["generated"] == kind;
            let text = |part: &Value| part["text"].as_str().unwrap().to_owned();
            let other = said(&mut theirs.iter().filter(is).map(text));
            if !mine.is_empty() || !other.is_empty() {
                self.text(&format!("{name} {kind}"), &mine, &other, most);
            }
        }
        let mine: Vec<_> = ours.iter().filter(|part| part.vector.is_some()).collect();
        let other: Vec<_> = theirs
            .iter()
            .filter(|part| part["vector"].is_array())
            .collect();
        let count = format!("{name}: {} and {} vectors", mine.len(), other.len());
        self.check(mine.len() == other.len(), count);
        for (mine, other) in mine.into_iter().zip(other) {
            let metadata = mine.metadata.value().to_serde();
            let told = metadata.to_string();
            self.check(metadata == other["metadata"], format!("{name}: {told}"));
            self.check(
                mine.offset_ms == other["offset_ms"].as_f64(),
                format!("{name}: offset"),
            );
            // A page may use a font that is not in it, and each version takes another instead.
            let page = metadata["modality"] == "pdf_page";
            let least = if page { 0.999 } else { 0.9999 };
            let vector = mine.vector.as_deref().unwrap();
            self.alike(name, vector, &other["vector"], least);
        }
    }

    fn voices(&mut self, what: &str, ours: &Diarization, theirs: &Value) {
        let turns = ours.turns.iter();
        let mine: Vec<f64> = turns
            .flat_map(|turn| [turn.start, turn.end, f64::from(turn.voice)])
            .collect();
        let turns = theirs["turns"].as_array().unwrap().iter();
        let other: Vec<f64> = turns
            .flat_map(|turn| ["start", "end", "voice"].map(|key| turn[key].as_f64().unwrap()))
            .collect();
        self.near(&format!("{what} turns"), &mine, &other, 0.02);
        let voices = theirs["voices"].as_array().unwrap();
        let (one, other) = (ours.voices.len(), voices.len());
        self.check(one == other, format!("{what}: {one} and {other} voices"));
        for (mine, other) in ours.voices.iter().zip(voices) {
            self.vector(what, &mine.embedding, &other["embedding"]);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "it needs the libraries and the models"]
async fn the_real_models_find_what_the_published_version_finds() {
    let variable = |name: &str| PathBuf::from(std::env::var_os(name).unwrap());
    let memory = variable("AGENTHUB_REAL_MODELS");
    let local = Local::new(
        &memory,
        Shared {
            program: Program {
                executable: env!("CARGO_BIN_EXE_agenthub-infer").into(),
                libraries: variable("AGENTHUB_MODEL_LIBRARIES"),
            },
            source: Source {
                client: hub_mcp::network::download_client().unwrap(),
                mirror: None,
            },
            idle: Duration::from_secs(30),
        },
    );
    install(&local).await;

    let folder = std::env::temp_dir().join(format!("hub-models-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&folder).unwrap();
    reference("samples", &memory, &folder);
    reference("read", &memory, &folder);
    let read = std::fs::read(folder.join("read.json")).unwrap();
    let read: Value = serde_json::from_slice(&read).unwrap();

    let mut compared = Compared::default();
    let run = Quiet(Cancel::never());
    for (query, theirs) in [(false, &read["texts"][0]), (true, &read["texts"][1])] {
        let given = read["given"].as_array().unwrap().iter();
        let texts: Vec<String> = given
            .map(|text| text.as_str().unwrap().to_owned())
            .collect();
        let config = AiConfig::default();
        let ours = local.embed(&config, texts, query, &run.0).await.unwrap();
        for (ours, theirs) in ours.vectors.iter().zip(theirs.as_array().unwrap()) {
            compared.vector("text", ours, theirs);
        }
    }
    let settings = MediaSettings {
        pdf: true,
        ocr: true,
        transcription: true,
        vision: true,
        audio: true,
        language: "en".to_owned(),
        automatic: true,
    };
    for (name, theirs) in read["files"].as_object().unwrap() {
        let data = std::fs::read(folder.join(name)).unwrap();
        let reader = Reader {
            engines: &local,
            settings: &settings,
            run: &run,
        };
        let mime = theirs["mime"].as_str().unwrap();
        let file = MediaFile { data: &data, mime };
        let ours = reader.read(file).await.unwrap();
        compared.file(name, &ours.parts, theirs);
    }
    for (name, theirs) in read["tracks"].as_object().unwrap() {
        let pcm = folder.join(name);
        let speech = local.detect_speech(&pcm, &run.0).await.unwrap();
        let ours: Vec<f64> = speech.iter().flat_map(|one| [one.start, one.end]).collect();
        let spans = theirs["speech"].as_array().unwrap().iter();
        let other = spans.flat_map(|one| ["start", "end"].map(|key| one[key].as_f64().unwrap()));
        compared.near(
            &format!("{name} speech"),
            &ours,
            &other.collect::<Vec<_>>(),
            0.001,
        );
        let heard = local.diarize(&pcm, Some(&speech), &run.0).await.unwrap();
        compared.voices(&format!("{name} heard"), &heard, &theirs["heard"]);
        let alone = local.diarize(&pcm, None, &run.0).await.unwrap();
        compared.voices(&format!("{name} alone"), &alone, &theirs["alone"]);
        let one = local.voiceprint(&pcm, &[(0.5, 6.0)], &run.0).await.unwrap();
        match one {
            Some(one) => compared.vector(&format!("{name} one voice"), &one, &theirs["one"]),
            None => compared.check(theirs["one"].is_null(), format!("{name}: no voice")),
        }
    }
    local.close().await;
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(compared.wrong.is_empty(), "{:#?}", compared.wrong);
}
