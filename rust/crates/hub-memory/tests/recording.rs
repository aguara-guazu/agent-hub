//! The job that turns a recording into a meeting, with this crate and with 1.0.3, each on a memory
//! of its own. The models and the decoder answer what the files say. Needs `node` and the compiled
//! packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;
#[path = "common/stand_in.rs"]
mod stand_in;

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{AllOn, context, fixtures, reference};
use hub_contracts::ContractError;
use hub_js::{JsValue, stringify};
use hub_memory::ai::{AiConfig, Embeddings, Extracted, Extraction, Infer, PdfPage, Usage};
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::module::{Job, JobRun, Module, Reply};
use hub_memory::sql::{jsons, read, write};
use hub_memory::store::Store;
use hub_memory::transcriptions::media::MODELS;
use hub_memory::transcriptions::operations::Transcriptions;
use hub_memory::transcriptions::recording_audio::{
    Phrase, Spoken as Heard, attribute, has_speech_energy, is_echo, merge, speech_windows,
};
use hub_memory::transcriptions::runtime::{
    Chunk, Diarization, Embedded, MediaEngines, PageUse, PdfText, Recognized, Region, Tool, Turn,
    Voiceprint,
};
use hub_memory::{JobFailure, Signals};
use serde_json::{Value, json};

struct Silent;

impl Signals for Silent {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

const MAGIC: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];

type Spoken = HashMap<u64, Vec<(f64, Option<f64>, String)>>;

#[derive(Default)]
struct State {
    states: HashMap<LocalModel, String>,
    installs: HashMap<LocalModel, String>,
    /// What an install ends in, and when.
    ending: HashMap<LocalModel, (Instant, String)>,
    spoken: Spoken,
    answers: VecDeque<Value>,
    calls: Vec<Value>,
}

/// The models of the steps: they note what they are asked.
struct Fake {
    state: Mutex<State>,
    decoder: PathBuf,
}

impl Fake {
    fn note(&self, call: Value) {
        self.state.lock().unwrap().calls.push(call);
    }
}

fn name_of(model: LocalModel) -> &'static str {
    MODELS.iter().find(|(_, one)| *one == model).unwrap().0
}

fn model_of(name: &str) -> LocalModel {
    MODELS.iter().find(|(one, _)| *one == name).unwrap().1
}

fn track(pcm: &Path) -> String {
    pcm.file_stem().unwrap().to_str().unwrap().to_owned()
}

/// What `models.json` beside the recording says a model finds in a track; 422 when it says "fail".
fn found(pcm: &Path, model: &str) -> Result<Value, JobFailure> {
    let text = fs::read(pcm.with_file_name("models.json")).unwrap();
    let all: Value = serde_json::from_slice(&text).unwrap();
    let value = all[track(pcm)][model].clone();
    if value == "fail" {
        return Err(ContractError::new(422, format!("no {model}")).into());
    }
    Ok(value)
}

fn pairs(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn float(value: &Value) -> f64 {
    value.as_f64().unwrap()
}

fn voice(value: &Value) -> u32 {
    u32::try_from(value.as_u64().unwrap()).unwrap()
}

impl Engines for Fake {
    fn model(&self, model: LocalModel) -> JsValue {
        let mut state = self.state.lock().unwrap();
        if let Some((at, ends)) = state.ending.get(&model).cloned()
            && Instant::now() >= at
        {
            state.ending.remove(&model);
            state.states.insert(model, ends);
        }
        let state = state.states.get(&model).map_or("ready", String::as_str);
        JsValue::from(&json!({ "state": state }))
    }
    fn install(&self, model: LocalModel) -> Result<JsValue, ContractError> {
        self.note(json!(["install", name_of(model)]));
        let mut state = self.state.lock().unwrap();
        if let Some(after) = state.installs.get(&model).cloned() {
            match after.strip_prefix("soon:") {
                Some(ends) => {
                    let at = Instant::now() + Duration::from_millis(500);
                    state.ending.insert(model, (at, ends.to_owned()));
                    state.states.insert(model, "installing".into());
                }
                None => {
                    state.states.insert(model, after);
                }
            }
        }
        Ok(JsValue::Null)
    }
    fn cancel(&self, _: LocalModel) -> Reply<'_, JsValue> {
        Box::pin(async { Ok(JsValue::Null) })
    }
    fn unload(&self, _: LocalModel) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn program<'a>(&'a self, _: Program, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { Ok(JsValue::Null) })
    }
    fn test<'a>(&'a self, _: Program, _: &'a str, _: &'a str, _: &'a Cancel) -> Reply<'a, JsValue> {
        Box::pin(async { Ok(JsValue::Null) })
    }
    fn ollama<'a>(&'a self, _: &'a str, _: &'a Cancel) -> Reply<'a, Vec<OllamaModel>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn preferred(&self) -> &'static str {
        "opencode"
    }
}

impl Infer for Fake {
    fn embed<'a>(
        &'a self,
        _: &'a AiConfig,
        _: Vec<String>,
        _: bool,
        _: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        unreachable!("naming embeds nothing")
    }

    fn extract<'a>(
        &'a self,
        _: &'a AiConfig,
        asked: &'a Extraction,
        _: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
        let from = asked.system.find("Review this chronological").unwrap();
        let content: Value = serde_json::from_str(&stringify(&asked.content)).unwrap();
        self.note(json!(["extract", &asked.system[from..], content]));
        let answer = self.state.lock().unwrap().answers.pop_front();
        Box::pin(async move {
            match answer.filter(|answer| answer != "fail") {
                Some(answer) => Ok(Extracted {
                    answer,
                    usage: Usage::default(),
                }),
                None => Err(ContractError::new(409, "no model").into()),
            }
        })
    }

    fn pdf_page<'a>(&'a self, _: Vec<u8>, _: u32, _: &'a Cancel) -> Reply<'a, PdfPage> {
        unreachable!("naming reads no page")
    }
}

impl MediaEngines for Fake {
    fn executable<'a>(&'a self, _: Tool, _: &'a Cancel) -> Reply<'a, PathBuf, JobFailure> {
        Box::pin(async { Ok(self.decoder.clone()) })
    }
    fn pdf_text<'a>(
        &'a self,
        _: &'a [u8],
        _: u32,
        _: PageUse,
        _: &'a Cancel,
    ) -> Reply<'a, PdfText, JobFailure> {
        unreachable!("a recording has no pages")
    }
    fn recognize<'a>(&'a self, _: &'a [u8], _: &'a Cancel) -> Reply<'a, Recognized, JobFailure> {
        unreachable!("a recording has no images")
    }
    fn embed_media<'a>(
        &'a self,
        _: Embedded<'a>,
        _: &'a Cancel,
    ) -> Reply<'a, Vec<f64>, JobFailure> {
        unreachable!("a recording is not embedded")
    }

    fn transcribe<'a>(
        &'a self,
        model: LocalModel,
        samples: &'a [f32],
        language: &'a str,
        _: &'a Cancel,
    ) -> Reply<'a, Vec<Chunk>, JobFailure> {
        let peak = samples
            .iter()
            .fold(0.0_f64, |peak, one| peak.max(f64::from(one.abs())));
        let code = (peak * 1000.0).round();
        self.note(json!([
            "transcribe",
            name_of(model),
            samples.len(),
            code,
            language
        ]));
        let spoken = self
            .state
            .lock()
            .unwrap()
            .spoken
            .get(&(code as u64))
            .cloned();
        let chunks = spoken.unwrap_or_default().into_iter();
        let chunks = chunks.map(|(start, end, text)| Chunk { start, end, text });
        let chunks = chunks.collect();
        Box::pin(async { Ok(chunks) })
    }

    fn detect_speech<'a>(
        &'a self,
        pcm: &'a Path,
        _: &'a Cancel,
    ) -> Reply<'a, Vec<Region>, JobFailure> {
        self.note(json!(["speech", track(pcm)]));
        let regions = found(pcm, "speech").map(|value| {
            pairs(&value)
                .map(|one| Region {
                    start: float(&one["start"]),
                    end: float(&one["end"]),
                })
                .collect()
        });
        Box::pin(async { regions })
    }

    fn diarize<'a>(
        &'a self,
        pcm: &'a Path,
        speech: Option<&'a [Region]>,
        _: &'a Cancel,
    ) -> Reply<'a, Diarization, JobFailure> {
        let heard = speech.map(|regions| {
            let each = |one: &Region| json!({ "start": one.start, "end": one.end });
            regions.iter().map(each).collect::<Vec<_>>()
        });
        self.note(json!(["diarize", track(pcm), heard]));
        let both = found(pcm, "turns").and_then(|turns| Ok((turns, found(pcm, "voices")?)));
        let made = both.map(|(turns, voices)| Diarization {
            turns: pairs(&turns)
                .map(|one| Turn {
                    start: float(&one["start"]),
                    end: float(&one["end"]),
                    voice: voice(&one["voice"]),
                })
                .collect(),
            voices: pairs(&voices)
                .map(|one| Voiceprint {
                    voice: voice(&one["voice"]),
                    seconds: float(&one["seconds"]),
                    embedding: pairs(&one["embedding"]).map(float).collect(),
                })
                .collect(),
        });
        Box::pin(async { made })
    }

    fn voiceprint<'a>(
        &'a self,
        pcm: &'a Path,
        intervals: &'a [(f64, f64)],
        _: &'a Cancel,
    ) -> Reply<'a, Option<Vec<f64>>, JobFailure> {
        let spans: Vec<Value> = intervals.iter().map(|(a, b)| json!([a, b])).collect();
        self.note(json!(["voiceprint", track(pcm), spans]));
        let print = found(pcm, "voiceprint").map(|value| {
            value
                .as_array()
                .map(|list| list.iter().map(float).collect())
        });
        Box::pin(async { print })
    }

    fn unload<'a>(&'a self, model: LocalModel, _: &'a Cancel) -> Reply<'a, (), JobFailure> {
        self.note(json!(["unload", name_of(model)]));
        Box::pin(async { Ok(()) })
    }
}

/// What a job tells.
struct Told {
    values: Mutex<Vec<Value>>,
    cancel: Cancel,
}

impl JobRun for Told {
    fn progress(&self, value: JsValue) -> Reply<'_, (), JobFailure> {
        let value = serde_json::from_str(&stringify(&value)).unwrap();
        self.values.lock().unwrap().push(value);
        Box::pin(async { Ok(()) })
    }
    fn cancel(&self) -> &Cancel {
        &self.cancel
    }
    fn check(&self) -> Result<(), JobFailure> {
        Ok(())
    }
}

fn refused(error: Option<&ContractError>) -> Value {
    match error {
        Some(error) => json!({ "refused": [error.status, error.message] }),
        None => json!({ "refused": "other" }),
    }
}

/// Identifiers are alike in the other run.
fn masked(value: &Value) -> Value {
    let id = regress::Regex::new("[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}").unwrap();
    let mut text = value.to_string();
    let found: Vec<_> = id.find_iter(&text).map(|found| found.range()).collect();
    for range in found.into_iter().rev() {
        text.replace_range(range, "<id>");
    }
    serde_json::from_str(&text).unwrap()
}

/// Both sides write numbers as JavaScript does.
fn rows(found: &JsValue) -> Value {
    serde_json::from_str(&stringify(found)).unwrap()
}

const TABLES: [(&str, &str); 6] = [
    (
        "recordings",
        "SELECT id,state,error,entity_id IS NOT NULL AS linked,speakers,audio_expires_at IS NOT \
         NULL AS expires FROM recordings ORDER BY id",
    ),
    (
        "versions",
        "SELECT s.external_id,e.title,v.metadata FROM versions v JOIN sources s ON \
         s.id=v.source_id JOIN entities e ON e.id=s.entity_id ORDER BY s.external_id,v.rowid",
    ),
    (
        "fragments",
        "SELECT s.external_id,f.ordinal,f.text,f.offset_ms,f.start_time,\
         f.end_time,f.metadata,p.title AS speaker FROM fragments f JOIN versions v ON \
         v.id=f.version_id JOIN sources s ON s.id=v.source_id LEFT JOIN entities p ON \
         p.id=f.speaker_id ORDER BY s.external_id,v.rowid,f.ordinal",
    ),
    (
        "links",
        "SELECT a.title,b.title AS other,l.type FROM links l JOIN entities a ON a.id=l.from_id \
         JOIN entities b ON b.id=l.to_id ORDER BY 1,2,3",
    ),
    (
        "identities",
        "SELECT i.external_id,p.title,p.data->>'email' AS email FROM identities i JOIN entities p \
         ON p.id=i.person_id ORDER BY 1",
    ),
    (
        "jobs",
        "SELECT kind,count(*) AS count FROM jobs GROUP BY kind ORDER BY kind",
    ),
];

#[tokio::test(flavor = "multi_thread")]
async fn the_same_recordings_become_the_same_meetings_as_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-recording-{}", uuid::Uuid::new_v4()));
    let (ours, theirs) = (base.join("ours"), base.join("theirs"));
    for side in [&ours, &theirs] {
        fs::create_dir_all(side.join("memory")).unwrap();
        let script = fixtures().join("analysis/fake-decoder.mjs");
        fs::copy(script, side.join("fake-decoder.mjs")).unwrap();
        let script = side.join("fake-decoder.mjs");
        stand_in::runs(&side.join("fake-decoder"), &[script.to_str().unwrap()]);
    }
    let file = fixtures().join("recording-steps.json");
    let steps: Vec<Value> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let expected = reference("recording-reference.mjs", &[&theirs, &file]);
    let expected: Value = serde_json::from_slice(&expected).unwrap();

    let store = Store::new(context(
        &ours.join("memory"),
        Arc::new(AllOn),
        Arc::new(Silent),
    ));
    let fake = Arc::new(Fake {
        state: Mutex::default(),
        decoder: ours.join(stand_in::file("fake-decoder")),
    });
    let plain = Transcriptions::new(store.clone(), fake.clone()).running(fake.clone());
    let naming = Transcriptions::new(store.clone(), fake.clone())
        .running(fake.clone())
        .naming(fake.clone());
    let mut named = false;
    let db = store.context.db.clone();
    let directory = |id: &str| ours.join("recordings").join(id);
    let execute = |statement: String| {
        let db = db.clone();
        async move {
            let work = move |sql: &hub_store::Transaction<'_>| {
                sql.query(&statement, &[])?;
                Ok(())
            };
            write(&db, work).await.unwrap();
        }
    };
    let mut different = Vec::new();
    for (at, step) in steps.iter().enumerate() {
        let (name, args) = (step[0].as_str().unwrap(), &step.as_array().unwrap()[1..]);
        let text = |index: usize| args[index].as_str().unwrap();
        let answer = match name {
            "import" => {
                store.ingest(Some(&args[0]), "tester", false).await.unwrap();
                Value::Null
            }
            "sql" => {
                let root = directory("").to_str().unwrap().to_owned();
                execute(text(0).replace("$DIR", &root)).await;
                Value::Null
            }
            "file" => {
                let (folder, spec) = (directory(text(0)), &args[2]);
                fs::create_dir_all(&folder).unwrap();
                let written = stringify(&JsValue::from(spec)).into_bytes();
                let content = match spec.as_str() {
                    Some(raw) => raw.as_bytes().to_vec(),
                    None if text(1).ends_with(".webm") => [&MAGIC[..], &written].concat(),
                    None => written,
                };
                fs::write(folder.join(text(1)), content).unwrap();
                Value::Null
            }
            "engine" => {
                let mut state = fake.state.lock().unwrap();
                let model = model_of(text(0));
                state.states.insert(model, text(1).to_owned());
                let after = args[2].as_str().unwrap_or_else(|| text(1)).to_owned();
                state.installs.insert(model, after);
                Value::Null
            }
            "spoken" => {
                let map = args[0].as_object().unwrap().iter().map(|(code, chunks)| {
                    let chunks = pairs(chunks).map(|one| {
                        let text = one[2].as_str().unwrap().to_owned();
                        (float(&one[0]), one[1].as_f64(), text)
                    });
                    (code.parse().unwrap(), chunks.collect())
                });
                fake.state.lock().unwrap().spoken = map.collect();
                Value::Null
            }
            "settings" => {
                let value = args[0].to_string().replace('\'', "''");
                execute(format!(
                    "INSERT INTO settings(key,value) VALUES('ai','{value}') ON CONFLICT(key) DO \
                     UPDATE SET value=excluded.value"
                ))
                .await;
                named = true;
                Value::Null
            }
            "model" => {
                let list = args[0].as_array().unwrap().iter().cloned().collect();
                fake.state.lock().unwrap().answers = list;
                Value::Null
            }
            "run" => {
                let asked = Job {
                    id: uuid::Uuid::new_v4().to_string(),
                    kind: "recording".into(),
                    payload: JsValue::from(&json!({ "recording_id": args[0] })),
                    attempts: 1,
                    max_attempts: 3,
                };
                let told = Told {
                    values: Mutex::default(),
                    cancel: Cancel::never(),
                };
                let module = if named { &naming } else { &plain };
                let failed = module.run_job(&asked, &told).await.err();
                let mut values = told.values.into_inner().unwrap();
                if let Some(failure) = failed {
                    values.push(refused(failure.error.as_deref()));
                }
                values.into()
            }
            "tamper" => {
                let path = directory(text(0)).join(format!("{}.f32.transcript.json", text(1)));
                let mut stored: serde_json::Map<String, Value> =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                stored.extend(args[2].as_object().unwrap().clone());
                fs::write(path, Value::from(stored).to_string()).unwrap();
                Value::Null
            }
            "pad" => {
                let path = directory(text(0)).join(format!("{}.f32.transcript.json", text(1)));
                let mut stored = fs::read(&path).unwrap();
                stored.resize(usize::try_from(args[2].as_u64().unwrap()).unwrap(), b' ');
                fs::write(path, stored).unwrap();
                Value::Null
            }
            "calls" => std::mem::take(&mut fake.state.lock().unwrap().calls).into(),
            "left" => {
                let mut names: Vec<_> = fs::read_dir(directory(text(0)))
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                let shown = names.into_iter().map(|name| {
                    let content = name
                        .ends_with(".json")
                        .then(|| fs::read_to_string(directory(text(0)).join(&name)).unwrap());
                    json!([name, content])
                });
                shown.collect::<Vec<_>>().into()
            }
            other => panic!("{other}"),
        };
        // Numbers are compared as JavaScript writes them.
        let answer = rows(&JsValue::from(&answer));
        let (here, there) = (masked(&answer), masked(&expected["answers"][at]));
        if here != there {
            different.push(format!("step {at} {name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    let tables = read(&db, |sql| {
        let mut found = Vec::new();
        for (name, query) in TABLES {
            found.push((name, jsons(&sql.query(query, &[])?)?));
        }
        Ok(found)
    });
    for (name, found) in tables.await.unwrap() {
        let (here, there) = (masked(&rows(&found)), masked(&expected["tables"][name]));
        if here != there {
            different.push(format!("{name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    let directory = ours.join("memory");
    let originals = read(&db, move |sql| {
        let query = "SELECT v.id FROM versions v JOIN sources s ON s.id=v.source_id ORDER BY \
                     s.external_id,v.rowid";
        let mut found = Vec::new();
        for row in sql.query(query, &[])? {
            let id = row.text("id").unwrap_or_default().to_owned();
            let kept = hub_memory::projects::sources::original(sql, &directory, &id)?;
            found.push(kept.get("original").cloned().unwrap_or(JsValue::Null));
        }
        Ok(JsValue::Array(found))
    });
    let originals = originals.await.unwrap();
    let here = masked(&rows(&originals)).to_string();
    let there = masked(&expected["originals"]).to_string();
    if here != there {
        different.push(format!("originals\n  here  {here}\n  1.0.3 {there}"));
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
    db.close();
    fs::remove_dir_all(base).unwrap();
}

fn phrase(start: f64, end: f64, text: &str) -> Phrase {
    Phrase {
        start,
        end,
        text: text.into(),
    }
}

/// The values at which each rule changes what is kept, as the comparisons of 1.0.3 read them.
#[test]
fn the_exact_limits_of_the_audio_rules_are_those_of_1_0_3() {
    // Three tenths of a second of sound are speech; a sample less is not.
    assert!(has_speech_energy(&vec![0.5; 4_800]));
    assert!(!has_speech_energy(&vec![0.5; 4_799]));

    // Pauses of three seconds are joined, up to windows of thirty.
    let region = |start: f64, end: f64| Region { start, end };
    let windows = |regions: &[Region]| speech_windows(regions, 100.0).len();
    assert_eq!(windows(&[region(0.0, 0.85), region(4.15, 5.0)]), 1);
    assert_eq!(windows(&[region(0.0, 0.85), region(4.16, 5.0)]), 2);
    assert_eq!(windows(&[region(0.0, 9.0), region(10.0, 29.85)]), 1);
    assert_eq!(windows(&[region(0.0, 9.0), region(10.0, 29.86)]), 2);

    // An echo has three words or more, seven of ten said by the call within three seconds.
    let echo = |own: &str, other: (f64, f64, &str)| {
        is_echo(
            &phrase(10.0, 12.0, own),
            &[phrase(other.0, other.1, other.2)],
        )
    };
    let said = "uno dos tres";
    assert!(echo(said, (7.0, 7.0, said)));
    assert!(echo(said, (15.0, 16.0, said)));
    assert!(!echo(said, (6.0, 6.99, said)));
    assert!(!echo(said, (15.01, 16.0, said)));
    assert!(!echo("uno dos", (10.0, 12.0, said)));
    let ten = "uno dos tres a b c d e f g";
    assert!(echo(ten, (10.0, 12.0, "uno dos tres a b c d")));
    assert!(!echo(ten, (10.0, 12.0, "uno dos tres a b c")));

    // Fragments join across two seconds and while they stay under 700 units.
    let merged = |first: &str, start: f64, second: &str| {
        let one = |start: f64, text: &str| Heard {
            phrase: phrase(start, start + 1.0, text),
            track: "system",
            voice: Some(1),
            owner: None,
        };
        merge(vec![one(0.0, first), one(start, second)]).len()
    };
    assert_eq!(merged("a", 3.0, "b"), 1);
    assert_eq!(merged("a", 3.01, "b"), 2);
    let half = "a".repeat(350);
    assert_eq!(merged(&half[1..], 1.0, &half), 1);
    assert_eq!(merged(&half, 1.0, &half), 2);

    // A phrase takes the voice of a turn up to a second away, and is nobody's when another voice
    // is heard in it for longer than the margin of that voice.
    let voice = |turns: &[(f64, f64, u32)]| {
        let turns: Vec<Turn> = turns
            .iter()
            .map(|&(start, end, voice)| Turn { start, end, voice })
            .collect();
        attribute(&phrase(10.0, 20.0, "a"), &turns).1
    };
    assert_eq!(voice(&[(21.0, 22.0, 1)]), Some(1));
    assert_eq!(voice(&[(21.01, 22.0, 1)]), None);
    assert_eq!(voice(&[(10.0, 19.0, 1), (19.75, 20.0, 2)]), Some(1));
    assert_eq!(voice(&[(10.0, 19.0, 1), (19.5, 20.0, 2)]), None);
    assert_eq!(voice(&[(10.0, 17.0, 1), (18.0, 20.0, 0)]), Some(1));
    assert_eq!(voice(&[(10.0, 17.0, 1), (17.5, 20.0, 0)]), None);
}
