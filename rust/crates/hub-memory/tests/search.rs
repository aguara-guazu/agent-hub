//! Random searches over a random memory, against 1.0.3. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use common::{AllOn, Dice, Nobody, context, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::memory::SEARCH_INPUT;
use hub_js::{JsValue, parse, stringify};
use hub_memory::ai::{
    AiConfig, Embeddings, Extracted, Extraction, Infer, NATIVE_EMBEDDING_MODEL, PdfPage,
    QueryVectors,
};
use hub_memory::projects::search::{global, search};
use hub_memory::store::Store;
use hub_memory::{Cancel, Error, JobFailure, Reply, Scope, Signals};
use hub_store::{Param, vector};
use serde_json::{Value, json};

const WORDS: [&str; 34] = [
    "red",
    "Redes",
    "disco",
    "discos",
    "acceso",
    "ACCESO",
    "migración",
    "migracion",
    "Ñandú",
    "año",
    "plan",
    "costo",
    "base",
    "datos",
    "subnet-privada",
    "10.0.0.1",
    "a_b",
    "100%",
    "C:\\ruta",
    "«cita»",
    "nube",
    "x",
    "de",
    "la",
    "l'eau",
    "straße",
    "日本語",
    "データ",
    "🚀",
    "or",
    "not",
    "and",
    "riesgo",
    "reunión",
];
const WIDTH: usize = 24;

type Vectors = BTreeMap<String, Vec<f64>>;

struct Nothing;

impl Signals for Nothing {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

/// The vectors were made with the searches; without one, the engine fails.
struct Given(Vectors);

impl Infer for Given {
    fn embed<'a>(
        &'a self,
        config: &'a AiConfig,
        texts: Vec<String>,
        query: bool,
        _: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        assert!(query);
        let vector = self.0.get(&texts[0]).cloned();
        Box::pin(async move {
            let vector = vector.ok_or_else(JobFailure::default)?;
            Ok(Embeddings {
                model: config.embedding_model.clone(),
                vectors: vec![vector],
            })
        })
    }
    fn extract<'a>(
        &'a self,
        _: &'a AiConfig,
        _: &'a Extraction,
        _: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
        Box::pin(async { Err(JobFailure::default()) })
    }
    fn pdf_page<'a>(&'a self, file: Vec<u8>, page: u32, cancel: &'a Cancel) -> Reply<'a, PdfPage> {
        Nobody.pdf_page(file, page, cancel)
    }
}

fn numbered(kind: u32, at: usize) -> String {
    format!("{kind:08x}-0000-4000-8000-{at:012x}")
}

/// Near those of the texts that share its words.
fn vector_of(text: &str, dice: &mut Dice) -> Vec<f64> {
    let mut sum = vec![0.0; WIDTH];
    for word in text.split_whitespace() {
        let seed = word.bytes().fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        let mut own = Dice(seed | 1);
        sum.iter_mut()
            .for_each(|x| *x += own.roll(2001) as f64 / 1000.0 - 1.0);
    }
    sum.iter_mut()
        .for_each(|x| *x += dice.roll(1001) as f64 / 2000.0 - 0.25);
    sum
}

const PROJECT: u32 = 1;
const PERSON: u32 = 2;
const SOURCE: u32 = 3;
const FRAGMENT: u32 = 4;
const FACT: u32 = 5;
const VERSION: u32 = 6;
const PROJECTS: usize = 5;
const PEOPLE: usize = 6;
/// Archived.
const CLOSED: usize = 4;

async fn fill(store: &Store, dice: &mut Dice, sources: usize) {
    let mut rows: Vec<(&'static str, Vec<Param>)> = Vec::new();
    let at = |second: usize| {
        let (hour, minute, second) = (second / 3600 % 24, second / 60 % 60, second % 60);
        format!(
            "2026-03-0{}T{hour:02}:{minute:02}:{second:02}.000Z",
            second % 9 + 1
        )
    };
    let mut clock = 0;
    let mut entity = |id: &str, kind: &str, title: String, data: Value| {
        clock += 7;
        let data = Param::Json(JsValue::from(&data));
        let created = at(clock);
        let values = vec![
            id.into(),
            kind.into(),
            title.into(),
            data,
            created.as_str().into(),
            created.into(),
        ];
        (
            "INSERT INTO entities(id,kind,title,data,created_at,updated_at) VALUES($1,$2,$3,$4,$5,$6)",
            values,
        )
    };
    for n in 0..PROJECTS {
        let data = match n {
            3 => json!({ "merged_into": numbered(PROJECT, 0) }),
            _ => json!({ "description": dice.text(&WORDS, 5, " ") }),
        };
        rows.push(entity(
            &numbered(PROJECT, n),
            "project",
            dice.text(&WORDS, 3, " "),
            data,
        ));
    }
    let closed = numbered(PROJECT, CLOSED);
    rows.push((
        "INSERT INTO project_archive_state(project_id,archived_at,version) VALUES($1,now(),1)",
        vec![closed.into()],
    ));
    for n in 0..PEOPLE {
        let data = json!({ "email": format!("p{n}@example.com") });
        rows.push(entity(
            &numbered(PERSON, n),
            "person",
            dice.text(&WORDS, 2, " "),
            data,
        ));
    }
    let link = |id: String, from: &str, to: usize| {
        let values = vec![id.into(), from.into(), numbered(PROJECT, to).into()];
        (
            "INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'project')",
            values,
        )
    };
    let mut said = 0;
    for n in 0..sources {
        let id = numbered(SOURCE, n);
        let kind = dice.pick(&["meeting", "event", "document", "message", "issue", "note"]);
        let occurred = (dice.roll(2) == 0).then(|| at(dice.roll(90_000)));
        let mut data = json!({ "occurred_at": occurred });
        if kind == "note" {
            data["text"] = dice.text(&WORDS, 6, " ").into();
        }
        rows.push(entity(&id, kind, dice.text(&WORDS, 4, " "), data));
        let status = if dice.roll(12) == 0 {
            "deleted"
        } else {
            "active"
        };
        let provider = dice.pick(&["manual", "google", "slack", "jira"]);
        rows.push((
            "INSERT INTO sources(id,entity_id,provider,account,external_id,status,url) VALUES($1,$1,$2,'',$1,$3,$4)",
            vec![id.as_str().into(), provider.into(), status.into(), (dice.roll(2) == 0).then_some("https://example.com/a").into()],
        ));
        let mut linked = Vec::new();
        for project in 0..PROJECTS {
            if dice.roll(4) == 0 {
                rows.push(link(numbered(100 + project as u32, n), &id, project));
                linked.push(project);
            }
        }
        for version in 0..=dice.roll(2) {
            let version = numbered(VERSION + version as u32, n);
            rows.push((
                "INSERT INTO versions(id,source_id,content_hash,original_path) VALUES($1,$2,$1,$1)",
                vec![version.as_str().into(), id.as_str().into()],
            ));
            rows.push((
                "UPDATE sources SET current_version_id=$1 WHERE id=$2",
                vec![version.as_str().into(), id.as_str().into()],
            ));
            for ordinal in 0..dice.roll(7) {
                let fragment = numbered(FRAGMENT, said);
                said += 1;
                let text = dice.text(&WORDS, 12, " ");
                let metadata = match dice.roll(6) {
                    0 => {
                        json!({ "attachment": { "filename": "a.mp3", "mime_type": "audio/mpeg" }, "end_offset_ms": 9, "page": 2 })
                    }
                    _ => json!({}),
                };
                let speaker = (dice.roll(2) == 0).then(|| numbered(PERSON, dice.roll(PEOPLE)));
                let start = (dice.roll(3) == 0).then(|| at(dice.roll(90_000)));
                rows.push((
                    "INSERT INTO fragments(id,version_id,ordinal,text,speaker_id,start_time,offset_ms,metadata) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
                    vec![
                        fragment.as_str().into(), version.as_str().into(), (ordinal as f64).into(), text.as_str().into(),
                        speaker.into(), start.into(), (dice.roll(2) == 0).then_some(5).into(), Param::Json(JsValue::from(&metadata)),
                    ],
                ));
                for project in &linked {
                    if dice.roll(3) > 0 {
                        rows.push((
                            "INSERT INTO fragment_projects(fragment_id,project_id) VALUES($1,$2)",
                            vec![fragment.as_str().into(), numbered(PROJECT, *project).into()],
                        ));
                    }
                }
                let model = if dice.roll(9) == 0 {
                    "other"
                } else {
                    NATIVE_EMBEDDING_MODEL
                };
                if dice.roll(9) > 0 {
                    let stored = vector::stored(&vector_of(&text, dice));
                    rows.push((
                        "INSERT INTO embeddings(fragment_id,model,dimension,embedding) VALUES($1,$2,$3,$4)",
                        vec![fragment.into(), model.into(), (WIDTH as f64).into(), stored.into()],
                    ));
                }
            }
        }
    }
    for n in 0..sources / 2 {
        let id = numbered(FACT, n);
        let state = dice.pick(&["pending", "accepted", "rejected"]);
        let stale = [json!(true), json!(false), Value::Null, json!("true")][dice.roll(4)].clone();
        let data = json!({ "category": "decision", "review_state": state, "stale": stale, "text": dice.text(&WORDS, 9, " ") });
        rows.push(entity(&id, "fact", dice.text(&WORDS, 4, " "), data));
        if dice.roll(3) == 0 {
            rows.push(link(numbered(200, n), &id, dice.roll(PROJECTS)));
        }
    }
    let ids: Vec<String> = rows
        .iter()
        .filter(|(query, _)| query.starts_with("INSERT INTO entities"))
        .map(|(_, values)| match &values[0] {
            Param::Text(id) => id.clone(),
            _ => panic!(),
        })
        .collect();
    for id in ids {
        if dice.roll(6) == 0 {
            continue;
        }
        let hash = if dice.roll(8) == 0 {
            "'old'"
        } else {
            "md5(memory_entity_text(title,data))"
        };
        let stored = vector::stored(&vector_of(dice.pick(&WORDS), dice));
        let values = vec![
            id.into(),
            NATIVE_EMBEDDING_MODEL.into(),
            (WIDTH as f64).into(),
            stored.into(),
        ];
        let query = match hash {
            "'old'" => {
                "INSERT INTO entity_embeddings(entity_id,model,dimension,embedding,content_hash) VALUES($1,$2,$3,$4,'old')"
            }
            _ => {
                "INSERT INTO entity_embeddings(entity_id,model,dimension,embedding,content_hash) SELECT id,$2,$3,$4,md5(memory_entity_text(title,data)) FROM entities WHERE id=$1"
            }
        };
        rows.push((query, values));
    }
    let work = move |sql: &hub_store::Transaction<'_>| {
        for (query, values) in &rows {
            sql.query(query, values)?;
        }
        Ok(())
    };
    store.context.db.write(work).await.unwrap();
}

fn words(dice: &mut Dice) -> String {
    const PIECES: [&str; 26] = [
        "re",
        "ed",
        "disc",
        "esco",
        "migr",
        "nd",
        "%",
        "_",
        "\\",
        "\\%",
        "*",
        "(",
        "\"",
        "\"\"",
        "-",
        "--",
        "OR",
        "Or",
        "or",
        "",
        "\"red disco\"",
        "-\"la nube\"",
        "-red",
        "-de",
        "\u{a0}",
        "ion",
    ];
    let count = dice.roll(4);
    let mut parts = Vec::new();
    for _ in 0..count {
        parts.push(match dice.roll(3) {
            0 => dice.pick(&PIECES).to_owned(),
            1 => dice.pick(&WORDS).to_owned(),
            _ => {
                let word: Vec<char> = dice.pick(&WORDS).chars().collect();
                let from = dice.roll(word.len());
                word[from..].iter().take(dice.roll(4) + 1).collect()
            }
        });
    }
    let between = dice.pick(&[" ", " ", " ", "", "  "]);
    parts.join(between)
}

fn searched(dice: &mut Dice) -> Value {
    let global = dice.roll(2) == 0;
    let mut input = json!({ "query": words(dice) });
    let mut maybe = |dice: &mut Dice, key: &str, value: Value| {
        if dice.roll(6) == 0 {
            input[key] = value;
        }
    };
    let (project, person) = (dice.roll(PROJECTS + 1), dice.roll(PEOPLE + 1));
    maybe(dice, "project_id", numbered(PROJECT, project).into());
    let kind = dice.pick(&[
        "meeting", "document", "note", "fact", "project", "person", "nope",
    ]);
    maybe(dice, "kind", kind.into());
    maybe(dice, "from", "2026-03-04T00:00:00-03:00".into());
    let (limit, offset) = (dice.roll(52), dice.roll(30));
    maybe(dice, "limit", limit.into());
    maybe(dice, "offset", offset.into());
    if !global {
        maybe(dice, "person_id", numbered(PERSON, person).into());
        maybe(dice, "provider", "slack".into());
        maybe(dice, "to", "2026-03-06T00:00:00Z".into());
        maybe(dice, "unassigned", true.into());
        let mode = dice.pick(&["text", "semantic", "hybrid"]);
        maybe(dice, "mode", mode.into());
        maybe(dice, "limit", limit.to_string().into());
    }
    let project =
        (!global && dice.roll(8) == 0).then(|| numbered(PROJECT, dice.pick(&[0, CLOSED])));
    json!({ "global": global, "input": input, "project": project, "off": dice.roll(12) == 0 })
}

async fn compare(name: &str, sources: usize, count: usize) {
    let directory = std::env::temp_dir().join(format!("hub-search-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let mut dice = Dice(0x5EED + sources as u64);
    let store = Store::new(context(&directory, Arc::new(AllOn), Arc::new(Nothing)));
    fill(&store, &mut dice, sources).await;
    let searches: Vec<Value> = (0..count).map(|_| searched(&mut dice)).collect();
    let mut vectors = Vectors::new();
    for asked in &searches {
        let text = asked["input"]["query"].as_str().unwrap().trim();
        if dice.roll(10) > 0 {
            vectors.insert(text.to_owned(), vector_of(text, &mut dice));
        }
    }

    let queries = QueryVectors::new(Arc::new(Given(vectors.clone())));
    let mut ours = Vec::new();
    for asked in &searches {
        let enabled = asked["off"] != true;
        let config = json!({ "embeddings_enabled": enabled });
        let query = "INSERT OR REPLACE INTO settings(key,value) VALUES('ai',$1)";
        let config = vec![Param::Json(JsValue::from(&config))];
        store.context.db.query(query, config).await.unwrap();
        let (input, never) = (&asked["input"], Cancel::never());
        let scope = Scope(asked["project"].as_str().map(str::to_owned));
        let answer = match asked["global"] == true {
            true => global::search(&store, &queries, Some(input), &never).await,
            false => match SEARCH_INPUT.parse(Some(input)) {
                Ok(input) => search(&store, &queries, input, scope).await,
                Err(error) => Err(Error::from(ContractError::from(error))),
            },
        };
        ours.push(answer.unwrap_or_else(|error| {
            let error = ContractError::from(error);
            JsValue::from(&json!({ "refused": [error.status, error.message] }))
        }));
    }
    let theirs = reference(
        &directory,
        &json!({ "vectors": vectors, "searches": searches }),
    );
    let mut different = Vec::new();
    for ((asked, ours), theirs) in searches.iter().zip(&ours).zip(&theirs) {
        if ours != theirs {
            let (ours, theirs) = (stringify(ours), stringify(theirs));
            let at = ours
                .bytes()
                .zip(theirs.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            let shown = |text: &str| {
                let text: Vec<char> =
                    String::from_utf8_lossy(&text.as_bytes()[at.saturating_sub(120)..])
                        .chars()
                        .take(400)
                        .collect();
                text.into_iter().collect::<String>()
            };
            different.push(format!(
                "{asked}\n  here  {}\n  1.0.3 {}",
                shown(&ours),
                shown(&theirs)
            ));
        }
    }
    let found = |answers: &[JsValue]| {
        let some = |answer: &&JsValue| matches!(answer.get("items"), Some(JsValue::Array(items)) if !items.is_empty());
        answers.iter().filter(some).count()
    };
    assert!(found(&ours) > count / 2);
    assert!(
        different.is_empty(),
        "{} of {count}\n{}",
        different.len(),
        different
            .iter()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert_eq!(theirs.len(), count);
    store.context.db.close();
    tokio::time::sleep(Duration::from_millis(1)).await;
    std::fs::remove_dir_all(directory).unwrap();
}

fn reference(directory: &Path, asked: &Value) -> Vec<JsValue> {
    let file = directory.join("searches.json");
    std::fs::write(&file, asked.to_string()).unwrap();
    let output = Command::new("node")
        .arg(fixtures().join("search-reference.mjs"))
        .arg(directory)
        .arg(&file)
        .env("REPOSITORY", repository())
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(output.status.success());
    match parse(&String::from_utf8(output.stdout).unwrap()).unwrap() {
        JsValue::Array(answers) => answers,
        _ => panic!(),
    }
}

#[tokio::test]
async fn a_small_memory_is_searched_as_by_1_0_3() {
    compare("small", 40, 1200).await;
}

/// More than each way of searching contributes.
#[tokio::test]
async fn a_large_memory_is_searched_as_by_1_0_3() {
    compare("large", 420, 600).await;
}
