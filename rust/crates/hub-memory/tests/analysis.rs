//! The job that reads files with the local models, with this crate and with 1.0.3, each on a
//! memory of its own. The models and the decoder answer what the files say. Needs `node` and the
//! compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;
#[path = "common/stand_in.rs"]
mod stand_in;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::{AllOn, context, fixtures, reference};
use hub_contracts::ContractError;
use hub_js::{JsValue, stringify};
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_memory::module::{Call, Job, JobRun, Module, Reply};
use hub_memory::sql::{jsons, read, write};
use hub_memory::store::Store;
use hub_memory::transcriptions::media::MODELS;
use hub_memory::transcriptions::operations::Transcriptions;
use hub_memory::transcriptions::runtime::{
    Chunk, Diarization, Embedded, MediaEngines, PageUse, Paragraph, PdfText, Recognized, Region,
    Tool,
};
use hub_memory::{Caller, JobFailure, Scope, Signals};
use serde_json::{Value, json};

struct Silent;

impl Signals for Silent {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

const MAGIC: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

fn spec(data: &[u8]) -> Value {
    let from = data.iter().position(|byte| *byte == b'{').unwrap();
    serde_json::from_slice(&data[from..]).unwrap()
}

fn vector(first: f64, kind: f64) -> Vec<f64> {
    let mut vector = vec![0.5; 768];
    vector[0] = first;
    vector[1] = kind;
    vector
}

/// The models of the steps: they note what they are asked.
struct Fake {
    db: hub_store::Database,
    states: Mutex<HashMap<LocalModel, String>>,
    calls: Mutex<Vec<Value>>,
    decoder: PathBuf,
}

impl Fake {
    fn note(&self, call: Value) {
        self.calls.lock().unwrap().push(call);
    }
}

fn name_of(model: LocalModel) -> &'static str {
    MODELS.iter().find(|(_, one)| *one == model).unwrap().0
}

impl Engines for Fake {
    fn model(&self, model: LocalModel) -> JsValue {
        let states = self.states.lock().unwrap();
        let state = states.get(&model).map_or("ready", String::as_str);
        JsValue::from(&json!({ "state": state }))
    }
    fn install(&self, _: LocalModel) -> Result<JsValue, ContractError> {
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

impl MediaEngines for Fake {
    fn executable<'a>(&'a self, _: Tool, _: &'a Cancel) -> Reply<'a, PathBuf, JobFailure> {
        Box::pin(async { Ok(self.decoder.clone()) })
    }

    fn pdf_text<'a>(
        &'a self,
        data: &'a [u8],
        page: u32,
        wanted: PageUse,
        _: &'a Cancel,
    ) -> Reply<'a, PdfText, JobFailure> {
        self.note(json!(["pdf", page, wanted.vision, wanted.ocr]));
        let pages = spec(data)["pages"].clone();
        let found = pages[page as usize - 1].clone();
        let image = (!found[2].is_null() && (wanted.vision || wanted.ocr)).then(|| {
            let written = stringify(&JsValue::from(&found[2]));
            [&MAGIC[..], written.as_bytes()].concat()
        });
        let read = PdfText {
            pages: u32::try_from(pages.as_array().unwrap().len()).unwrap(),
            text: match found[0].as_u64() {
                Some(length) => "é".repeat(usize::try_from(length).unwrap()),
                None => found[0].as_str().unwrap().to_owned(),
            },
            needs_ocr: found[1] == true,
            image,
        };
        Box::pin(async { Ok(read) })
    }

    fn recognize<'a>(
        &'a self,
        image: &'a [u8],
        _: &'a Cancel,
    ) -> Reply<'a, Recognized, JobFailure> {
        self.note(json!(["ocr", image.len()]));
        let found = spec(image);
        let meanwhile = found["meanwhile"].as_str().map(str::to_owned);
        let number = |value: &Value| value.as_f64().unwrap_or_default();
        let size = |name: &str| u32::try_from(found[name].as_u64().unwrap_or_default()).unwrap();
        let paragraphs = found["paragraphs"].as_array().map(|paragraphs| {
            paragraphs
                .iter()
                .map(|one| Paragraph {
                    text: one[0].as_str().unwrap().to_owned(),
                    confidence: number(&one[1]),
                    x0: number(&one[2]),
                    y0: number(&one[3]),
                    x1: number(&one[4]),
                    y1: number(&one[5]),
                })
                .collect()
        });
        let read = Recognized {
            width: size("width"),
            height: size("height"),
            paragraphs,
            text: found["text"].as_str().unwrap_or_default().to_owned(),
            confidence: number(&found["confidence"]),
        };
        Box::pin(async move {
            if let Some(statement) = meanwhile {
                let work = move |sql: &hub_store::Transaction<'_>| {
                    sql.query(&statement, &[])?;
                    Ok(())
                };
                write(&self.db, work).await.unwrap();
            }
            Ok(read)
        })
    }

    fn embed_media<'a>(
        &'a self,
        input: Embedded<'a>,
        _: &'a Cancel,
    ) -> Reply<'a, Vec<f64>, JobFailure> {
        let wrong = match input {
            Embedded::Image(image) => spec(image)["vector"].as_str().map(str::to_owned),
            _ => None,
        };
        let (kind, size, code) = match input {
            Embedded::Image(image) => ("image", image.len() as f64, 1.0),
            Embedded::Audio(samples) => ("audio", samples.len() as f64, 2.0),
            Embedded::Video { frames, seconds } => {
                ("video", frames.len() as f64 * 1000.0 + seconds, 3.0)
            }
        };
        self.note(json!(["embed", kind, size]));
        let made = match wrong.as_deref() {
            Some("short") => vector(size, code).split_off(1),
            Some("nan") => vector(f64::NAN, code),
            _ => vector(size, code),
        };
        Box::pin(async { Ok(made) })
    }

    fn transcribe<'a>(
        &'a self,
        _: LocalModel,
        samples: &'a [f32],
        language: &'a str,
        _: &'a Cancel,
    ) -> Reply<'a, Vec<Chunk>, JobFailure> {
        let code = (f64::from(samples[0]) * 1000.0).round();
        self.note(json!(["transcribe", samples.len(), code, language]));
        let chunk = |start: f64, end: Option<f64>, text: &str| Chunk {
            start,
            end,
            text: text.to_owned(),
        };
        let spoken = if code == 100.0 {
            vec![
                chunk(0.0, Some(2.5), "hola"),
                chunk(-1.0, None, "  fin "),
                chunk(29.0, Some(40.0), "largo"),
                chunk(3.0, Some(4.0), "   "),
            ]
        } else if code == 200.0 {
            vec![chunk(1.0006, Some(1.0016), "dos")]
        } else {
            Vec::new()
        };
        Box::pin(async { Ok(spoken) })
    }

    fn detect_speech<'a>(
        &'a self,
        _: &'a Path,
        _: &'a Cancel,
    ) -> Reply<'a, Vec<Region>, JobFailure> {
        unreachable!("a stored file is not a recording")
    }

    fn diarize<'a>(
        &'a self,
        _: &'a Path,
        _: Option<&'a [Region]>,
        _: &'a Cancel,
    ) -> Reply<'a, Diarization, JobFailure> {
        unreachable!("a stored file is not a recording")
    }

    fn voiceprint<'a>(
        &'a self,
        _: &'a Path,
        _: &'a [(f64, f64)],
        _: &'a Cancel,
    ) -> Reply<'a, Option<Vec<f64>>, JobFailure> {
        unreachable!("a stored file is not a recording")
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

/// Identifiers, instants and hashes of a run are alike in the other one.
fn masked(value: &Value) -> Value {
    let id = regress::Regex::new("[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}").unwrap();
    let instant = regress::Regex::new(r"20\d\d-\d\d-\d\dT[\d:.]+Z").unwrap();
    let key = regress::Regex::new("[0-9a-f]{64}").unwrap();
    let mut text = value.to_string();
    for (form, shown) in [(&id, "<id>"), (&instant, "<time>"), (&key, "<hash>")] {
        let found: Vec<_> = form.find_iter(&text).map(|found| found.range()).collect();
        for range in found.into_iter().rev() {
            text.replace_range(range, shown);
        }
    }
    serde_json::from_str(&text).unwrap()
}

/// Both sides write numbers as JavaScript does.
fn rows(found: &JsValue) -> Value {
    serde_json::from_str(&stringify(found)).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_files_are_read_as_1_0_3() {
    let base = std::env::temp_dir().join(format!("hub-analysis-{}", uuid::Uuid::new_v4()));
    let (ours, theirs) = (base.join("ours"), base.join("theirs"));
    for side in [&ours, &theirs] {
        fs::create_dir_all(side.join("memory")).unwrap();
        let script = fixtures().join("analysis/fake-decoder.mjs");
        fs::copy(script, side.join("fake-decoder.mjs")).unwrap();
        let script = side.join("fake-decoder.mjs");
        stand_in::runs(&side.join("fake-decoder"), &[script.to_str().unwrap()]);
    }
    let file = fixtures().join("analysis-steps.json");
    let steps: Vec<Value> = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let expected = reference("analysis-reference.mjs", &[&theirs, &file]);
    let expected: Value = serde_json::from_slice(&expected).unwrap();

    let store = Store::new(context(
        &ours.join("memory"),
        Arc::new(AllOn),
        Arc::new(Silent),
    ));
    let fake = Arc::new(Fake {
        db: store.context.db.clone(),
        states: Mutex::default(),
        calls: Mutex::default(),
        decoder: ours.join(stand_in::file("fake-decoder")),
    });
    let module = Transcriptions::new(store.clone(), fake.clone()).running(fake.clone());
    let db = store.context.db.clone();
    let mut different = Vec::new();
    for (at, step) in steps.iter().enumerate() {
        let (name, args) = (step[0].as_str().unwrap(), &step.as_array().unwrap()[1..]);
        let answer = match name {
            "import" => {
                store.ingest(Some(&args[0]), "tester", false).await.unwrap();
                Value::Null
            }
            "sql" => {
                let statement = args[0].as_str().unwrap().to_owned();
                let work = move |sql: &hub_store::Transaction<'_>| {
                    sql.query(&statement, &[])?;
                    Ok(())
                };
                write(&db, work).await.unwrap();
                Value::Null
            }
            "engine" => {
                let named = args[0].as_str().unwrap();
                let model = MODELS.iter().find(|(name, _)| *name == named).unwrap().1;
                let state = args[1].as_str().unwrap().to_owned();
                fake.states.lock().unwrap().insert(model, state);
                Value::Null
            }
            "queue" => {
                let call = Call {
                    operation: "process_files".into(),
                    raw: None,
                    input: json!({
                        "version_id": args[0].get("version_id"),
                        "force": args[0]["force"] == true,
                    }),
                    caller: Caller {
                        actor: "tester".into(),
                        agent: None,
                    },
                    scope: Scope::default(),
                    cancel: Cancel::never(),
                };
                match module.call(call).await {
                    Ok(answer) => rows(&answer),
                    Err(error) => refused(Some(&error)),
                }
            }
            "run" => {
                let queued = read(&db, |sql| {
                    let query = "SELECT id,payload FROM jobs WHERE kind='media' AND \
                                 state='queued' ORDER BY (SELECT s.external_id FROM versions v \
                                 JOIN sources s ON s.id=v.source_id WHERE \
                                 v.id=json_extract(jobs.payload,'$.version_id'))";
                    jsons(&sql.query(query, &[])?)
                });
                let queued = rows(&queued.await.unwrap());
                let mut done = Vec::new();
                for job in queued.as_array().unwrap() {
                    let id = job["id"].as_str().unwrap().to_owned();
                    let asked = Job {
                        id: id.clone(),
                        kind: "media".into(),
                        payload: JsValue::from(&job["payload"]),
                        attempts: 1,
                        max_attempts: 3,
                    };
                    let told = Told {
                        values: Mutex::default(),
                        cancel: Cancel::never(),
                    };
                    let failed = module.run_job(&asked, &told).await.err();
                    let mut values = told.values.into_inner().unwrap();
                    if let Some(failure) = failed {
                        values.push(refused(failure.error.as_deref()));
                    }
                    let work = move |sql: &hub_store::Transaction<'_>| {
                        let query = "UPDATE jobs SET state='completed' WHERE id=$1";
                        sql.query(query, &[id.into()])?;
                        Ok(())
                    };
                    write(&db, work).await.unwrap();
                    done.push(Value::from(values));
                }
                Value::from(done)
            }
            "calls" => std::mem::take(&mut *fake.calls.lock().unwrap()).into(),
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
        let of = |query: &str| jsons(&sql.query(query, &[])?);
        Ok([
            (
                "versions",
                of(
                    "SELECT s.external_id,v.metadata,s.current_version_id=v.id AS current FROM \
                    versions v JOIN sources s ON s.id=v.source_id ORDER BY s.external_id,v.rowid",
                )?,
            ),
            (
                "fragments",
                of(
                    "SELECT s.external_id,f.ordinal,f.text,f.offset_ms,f.metadata FROM fragments \
                    f JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id \
                    ORDER BY s.external_id,v.rowid,f.ordinal",
                )?,
            ),
            (
                "embeddings",
                of("SELECT s.external_id,f.ordinal,e.model,e.dimension,\
                    hex(substr(e.embedding,1,32)) AS head FROM embeddings e JOIN fragments f ON \
                    f.id=e.fragment_id JOIN versions v ON v.id=f.version_id JOIN sources s ON \
                    s.id=v.source_id ORDER BY s.external_id,v.rowid,f.ordinal")?,
            ),
            (
                "jobs",
                of(
                    "SELECT kind,payload->>'index_only' AS only,count(*) AS count FROM jobs GROUP BY 1,2 ORDER BY 1,2",
                )?,
            ),
            (
                "links",
                of(
                    "SELECT e.title,p.title AS project,l.type FROM links l JOIN entities e ON \
                    e.id=l.from_id JOIN entities p ON p.id=l.to_id ORDER BY 1,2",
                )?,
            ),
        ])
    });
    for (name, found) in tables.await.unwrap() {
        let (here, there) = (masked(&rows(&found)), masked(&expected["tables"][name]));
        if here != there {
            different.push(format!("{name}\n  here  {here}\n  1.0.3 {there}"));
        }
    }
    let ran = fs::read_to_string(ours.join("decoder.log")).unwrap_or_default();
    if expected["decoder"] != ran.as_str() {
        different.push(format!(
            "decoder\n  here  {ran}\n  1.0.3 {}",
            expected["decoder"]
        ));
    }
    assert!(different.is_empty(), "{}", different.join("\n"));
    db.close();
    fs::remove_dir_all(base).unwrap();
}
