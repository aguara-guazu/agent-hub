//! What the agents keep: durable memories with a key, and the housekeeping of them.

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::{id, instant};
use hub_contracts::schema::{Schema, array, boolean, number, object, one_of, string};
use hub_js::{JsValue, parse_date};
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use crate::ai::AiConfig;
use crate::data::{Data, hash, js, object as value, same, string as text_of, to_text};
use crate::error::{Error, Result};
use crate::jobs::enqueue;
use crate::module::{JobFailure, JobRun, Scope};
use crate::projects::entities::{
    Entity, audit, check_evidence, distinct, find, require_entity, require_writable,
};
use crate::projects::sources::{FRAGMENT_UNITS, ingest, prepare_parts};
use crate::sql::{count, json, jsons, one, text, write, write_blocking};
use crate::store::Store;
use crate::transcriptions::transcript::split_text;

const DAY_MS: i64 = 24 * 60 * 60_000;

pub static REMEMBER: LazyLock<Schema> = LazyLock::new(|| {
    let kinds = one_of(&["preference", "decision", "lesson", "procedure", "context"]);
    object(vec![
        ("key", string().trim().min(1).max(200)),
        ("title", string().trim().min(1).max(500)),
        ("text", string().trim().min(1).max(20_000)),
        ("project_id", id().optional()),
        ("category", kinds.default("context")),
        (
            "confidence",
            one_of(&["observed", "confirmed", "inferred"]).default("observed"),
        ),
        ("importance", number().int().min(1).max(5).default(3)),
        (
            "tags",
            array(string().trim().min(1).max(60))
                .max(20)
                .default(json!([])),
        ),
        ("evidence_ids", array(id()).max(100).default(json!([]))),
        ("expires_at", instant().optional()),
        ("expected_updated_at", instant().optional()),
        ("remote_processing", boolean().default(false)),
    ])
    .strict()
});
pub static MANAGE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("id", id()),
        ("action", one_of(&["archive", "restore", "pin", "unpin"])),
        ("reason", string().trim().min(1).max(1000)),
        ("duplicate_of", id().optional()),
        ("expected_updated_at", instant()),
    ])
    .strict()
});
pub static TIDY: LazyLock<Schema> = LazyLock::new(|| {
    let reason = string().trim().min(1).max(500);
    object(vec![
        ("project_id", id().optional()),
        ("force", boolean().default(false)),
        (
            "reason",
            reason.default("Mantenimiento periódico de recuerdos"),
        ),
    ])
    .strict()
});
pub static HEALTH: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("project_id", id().optional())]).strict());
pub static LIST: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_id", id().optional()),
        (
            "state",
            one_of(&["active", "archived", "all"]).default("active"),
        ),
        ("query", string().max(500).default("")),
        ("limit", number().int().min(1).max(100).default(30)),
        ("offset", number().int().min(0).default(0)),
    ])
    .strict()
});

/// The same instant, whatever the way it was written.
fn same_instant(a: &str, b: &str) -> bool {
    parse_date(a).is_some_and(|a| parse_date(b) == Some(a))
}

fn field<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str()
}

/// A key names one memory of its project: writing it again corrects it, as another version.
pub async fn remember(store: &Store, input: &Value, author: &str) -> Result<JsValue> {
    let (input, author) = (input.clone(), author.to_owned());
    let result = store.with_originals(move |store| {
        let directory = store.context.directory.clone();
        let saved = write_blocking(&store.context.db, move |sql| {
            save(sql, &directory, &input, &author)
        });
        let (answer, written) = saved?;
        if written {
            store.changed();
        }
        Ok(answer)
    });
    result.await
}

fn save(
    sql: &Transaction<'_>,
    directory: &Path,
    input: &Value,
    author: &str,
) -> Result<(JsValue, bool)> {
    let project = field(input, "project_id");
    if let Some(project) = project {
        require_writable(sql, project, Some("project"))?;
    }
    let ids = |key: &str| Data::new(Some(&JsValue::from(input))).strings(key);
    let evidence = ids("evidence_ids");
    check_evidence(sql, &evidence)?;
    let mut kept = input.as_object().cloned().unwrap_or_default();
    kept.shift_remove("expected_updated_at");
    let kept = Value::Object(kept);
    let signature = hash(&JsValue::from(&kept));
    let (key, title, body) = (&input["key"], &input["title"], &input["text"]);
    let external = format!(
        "memory:{}:{}",
        project.unwrap_or("global"),
        key.as_str().unwrap_or_default()
    );
    let previous = one(
        sql,
        "SELECT e.*,s.id AS source_id,s.current_version_id FROM entities e JOIN sources s ON \
         s.entity_id=e.id WHERE s.provider='manual' AND s.account='local' AND s.external_id=$1",
        &[external.as_str().into()],
    )?;
    if let Some(row) = &previous {
        let data = Data::new(row.json("data")?);
        let is = |key: &str, value: &Value| data.get(key) == Some(&JsValue::from(value));
        let unchanged = is("memory_payload_hash", &json!(signature))
            && row.text("title") == title.as_str()
            && is("text", body)
            && !is("memory_state", &json!("archived"));
        if unchanged {
            let answer = value([
                ("entity_id", js(text(row, "id"))),
                ("source_id", js(text(row, "source_id"))),
                ("version_id", js(text(row, "current_version_id"))),
                ("duplicate", js(true)),
            ]);
            return Ok((answer, false));
        }
        let current = text(row, "updated_at");
        let expected = field(input, "expected_updated_at");
        let message = "El recuerdo ya existe o cambió. Leelo con get_entity y enviá \
                       expected_updated_at para corregirlo.";
        let known = expected.is_some_and(|expected| same_instant(expected, &current));
        check(known, message, 409)?;
    }
    let mut fragments = split_text(body.as_str().unwrap_or_default(), FRAGMENT_UNITS);
    for fragment in &mut fragments {
        let metadata = &mut fragment.metadata;
        metadata.set("memory_payload_hash", signature.as_str());
    }
    let import = json!({
        "kind": "note",
        "title": title,
        "external_id": external,
        "project_ids": project.into_iter().collect::<Vec<_>>(),
        "metadata": {
            "agent_memory": true,
            "text": body,
            "memory_key": key,
            "memory_project_id": project,
            "memory_category": input["category"],
            "memory_confidence": input["confidence"],
            "memory_importance": input["importance"],
            "memory_tags": input["tags"],
            "memory_expires_at": input["expires_at"],
            "memory_state": "active",
            "memory_author": author,
            "memory_archive_reason": null,
            "memory_duplicate_of": null,
            "memory_payload_hash": signature,
            "remote_processing": input["remote_processing"],
        },
        "original": kept,
    });
    let prepared = prepare_parts(&import, fragments)?;
    let imported = ingest(sql, directory, &prepared, author, false)?;
    let entity = imported.entity_id.as_str();
    sql.query("DELETE FROM evidence WHERE entity_id=$1", &[entity.into()])?;
    for fragment in distinct(&evidence) {
        let query = "INSERT INTO evidence(entity_id,fragment_id) VALUES($1,$2)";
        sql.query(query, &[entity.into(), fragment.as_str().into()])?;
    }
    Ok((imported.json(), true))
}

/// Archives, restores or pins a memory. Its originals and its quotes stay.
pub fn manage(sql: &Transaction<'_>, input: &Value, author: &str) -> Result<JsValue> {
    let id = field(input, "id").unwrap_or_default();
    let action = field(input, "action").unwrap_or_default();
    let reason = input["reason"].clone();
    let entity = require_writable(sql, id, None)?;
    let is_memory = |entity: &Entity| entity.data.get("agent_memory") == Some(&JsValue::Bool(true));
    let message = "Esta operación es sólo para recuerdos del agente; los originales se conservan";
    check(is_memory(&entity), message, 409)?;
    let expected = field(input, "expected_updated_at").unwrap_or_default();
    let message = "El recuerdo cambió; volvé a leerlo antes de modificarlo";
    check(same_instant(&entity.updated_at, expected), message, 409)?;
    let other = field(input, "duplicate_of");
    let archived = js("archived");
    if let Some(other) = other {
        let message = "El destino del duplicado no es válido";
        check(action == "archive" && other != id, message, 422)?;
        let target = require_entity(sql, other, None)?;
        let scope = |entity: &Entity| entity.data.get("memory_project_id").cloned();
        let valid = is_memory(&target)
            && target.data.get("memory_state") != Some(&archived)
            && same(scope(&target).as_ref(), scope(&entity).as_ref());
        let message = "El recuerdo vigente debe estar activo y en el mismo ámbito";
        check(valid, message, 422)?;
    }
    let mut next = entity.data.clone();
    if action == "pin" || action == "unpin" {
        next.set("memory_pinned", action == "pin");
    } else {
        let archive = action == "archive";
        let state = if archive { "archived" } else { "active" };
        next.set("memory_state", state);
        next.set(
            "memory_archive_reason",
            if archive { reason.clone() } else { Value::Null },
        );
        next.set("memory_duplicate_of", other.filter(|_| archive));
        if !archive {
            next.set("memory_pinned", true);
        }
        let status = "UPDATE sources SET status=$2 WHERE entity_id=$1";
        sql.query(status, &[id.into(), state.into()])?;
    }
    let query = "UPDATE entities SET data=$2,updated_at=now() WHERE id=$1";
    sql.query(query, &[id.into(), Param::from(&next)])?;
    let mut after = next.clone();
    after.set("reason", reason);
    let action = format!("memory.{action}");
    audit(sql, id, &action, author, entity.json(), after.into_value())?;
    let or = |key: &str, other: JsValue| next.some(key).cloned().unwrap_or(other);
    let mut answer = Data::default();
    answer.set("id", id);
    if let Some(state) = next.get("memory_state") {
        answer.put("state".into(), state.clone());
    }
    let pinned = or("memory_pinned", JsValue::Bool(false));
    answer.put("pinned".into(), pinned);
    answer.set("retained_originals", true);
    Ok(answer.into_value())
}

fn key(project: Option<&str>) -> String {
    format!("memory-tidy:{}", project.unwrap_or("all"))
}

struct Review {
    last: JsValue,
    active: Option<Row>,
    due: bool,
}

fn review(sql: &Transaction<'_>, project: Option<&str>, now: i64) -> Result<Review> {
    if let Some(project) = project {
        require_entity(sql, project, Some("project"))?;
    }
    let own = [Param::from(key(project))];
    let last = one(sql, "SELECT value FROM settings WHERE key=$1", &own)?;
    let last = last.as_ref().map_or(Ok(None), |row| row.json("value"))?;
    let last = last.cloned().unwrap_or(JsValue::Null);
    let active = one(
        sql,
        "SELECT id,state,progress FROM jobs WHERE dedupe_key=$1 AND state IN \
         ('queued','running','waiting')",
        &own,
    )?;
    let finished = text_of(last.get("finished_at")).filter(|at| !at.is_empty());
    let old = match finished {
        Some(at) => parse_date(&at).is_some_and(|at| now - at >= DAY_MS),
        None => true,
    };
    Ok(Review {
        due: active.is_none() && old,
        last,
        active,
    })
}

pub fn health(sql: &Transaction<'_>, project: Option<&str>, now: i64) -> Result<JsValue> {
    let review = review(sql, project, now)?;
    let active = review.active.as_ref().map_or(Ok(JsValue::Null), json)?;
    Ok(value([
        ("last", review.last),
        ("active", active),
        ("due", js(review.due)),
    ]))
}

/// What a session needs to know of the housekeeping.
pub fn maintenance(sql: &Transaction<'_>, project: Option<&str>, now: i64) -> Result<JsValue> {
    let review = review(sql, project, now)?;
    let last = review.last.get("finished_at").cloned();
    let active = review.active.map(|job| {
        let of = |key: &str| js(text(&job, key));
        value([("id", of("id")), ("state", of("state"))])
    });
    Ok(value([
        ("due", js(review.due)),
        ("last_run", last.unwrap_or(JsValue::Null)),
        ("active", active.unwrap_or(JsValue::Null)),
    ]))
}

pub fn request_tidy(
    sql: &Transaction<'_>,
    input: &Value,
    author: &str,
    now: i64,
) -> Result<JsValue> {
    let project = field(input, "project_id");
    let review = review(sql, project, now)?;
    if let Some(project) = project {
        require_writable(sql, project, Some("project"))?;
    }
    if let Some(job) = &review.active {
        return Ok(value([
            ("queued", js(true)),
            ("job_id", js(text(job, "id"))),
            ("duplicate", js(true)),
        ]));
    }
    if input["force"] != true && !review.due {
        let reason = "La memoria ya se revisó en las últimas 24 horas";
        return Ok(value([
            ("queued", js(false)),
            ("reason", js(reason)),
            ("last", review.last),
        ]));
    }
    let mut payload = Data::new(Some(&JsValue::from(input)));
    payload.set("actor", author);
    let job = enqueue(sql, "tidy_memory", payload.into_value(), &key(project))?;
    Ok(value([
        ("queued", js(true)),
        ("job_id", js(text(&job, "id"))),
    ]))
}

pub fn list(sql: &Transaction<'_>, input: &Value, scope: &Scope) -> Result<JsValue> {
    let project = field(input, "project_id");
    if let Some(project) = project {
        require_entity(sql, project, Some("project"))?;
    }
    let visible = scope.project("e.data->>'memory_project_id'");
    let filter = format!(
        "{visible} AND e.data->>'agent_memory' IN (1,'true') AND ($1 IS NULL OR \
         e.data->>'memory_project_id'=$1) AND ($2='all' OR \
         COALESCE(e.data->>'memory_state','active')=$2) AND ($3='' OR ilike(e.title,'%'||$3||'%') \
         OR ilike(e.data->>'text','%'||$3||'%'))"
    );
    let mut params = vec![
        project.into(),
        field(input, "state").into(),
        field(input, "query").into(),
    ];
    let query = format!("SELECT count(*) AS total FROM entities e WHERE {filter}");
    let total = count(one(sql, &query, &params)?.as_ref(), "total");
    params.extend(["limit", "offset"].map(|key| Param::from(input[key].as_f64())));
    let items = sql.query(
        &format!(
            "SELECT e.* FROM entities e WHERE {filter} ORDER BY (e.data->>'memory_pinned') IN \
             (1,'true') DESC,CAST(e.data->>'memory_importance' AS INTEGER) DESC,e.updated_at \
             DESC,e.id LIMIT $4 OFFSET $5"
        ),
        &params,
    )?;
    Ok(value([
        ("items", jsons(&items)?),
        ("total", JsValue::Number(total)),
        ("limit", js(input["limit"].clone())),
        ("offset", js(input["offset"].clone())),
    ]))
}

struct Tidied {
    archived: Vec<String>,
    duplicates: usize,
}

/// Archives `row` when it expired or when `previous` says the same, unless something changed.
fn archive(
    sql: &Transaction<'_>,
    row: &Entity,
    previous: Option<&Entity>,
    author: &str,
) -> Result<()> {
    let mut input = json!({ "id": row.id, "action": "archive",
        "expected_updated_at": row.updated_at,
        "reason": "Venció la fecha de vigencia indicada al guardar el recuerdo" });
    if let Some(previous) = previous {
        let target = require_entity(sql, &previous.id, None)?;
        let current = target.data.get("memory_state") != Some(&js("archived"))
            && target.updated_at == previous.updated_at;
        check(current, "El recuerdo de destino cambió", 409)?;
        sql.query(
            "INSERT INTO evidence(entity_id,fragment_id) SELECT $1,fragment_id FROM evidence \
             WHERE entity_id=$2 ON CONFLICT DO NOTHING",
            &[previous.id.as_str().into(), row.id.as_str().into()],
        )?;
        input["reason"] = json!(format!("Duplicado exacto del recuerdo {}", previous.id));
        input["duplicate_of"] = json!(previous.id);
    }
    manage(sql, &input, author).map(|_| ())
}

/// What makes two memories the same: the same words of another project, or with another confidence
/// or validity, are another memory.
fn fingerprint(row: &Entity) -> String {
    let mut parts = Data::default();
    parts.set("title", row.title.as_str());
    for (name, key) in [
        ("text", "text"),
        ("project", "memory_project_id"),
        ("category", "memory_category"),
        ("confidence", "memory_confidence"),
        ("expiry", "memory_expires_at"),
        ("tags", "memory_tags"),
    ] {
        if let Some(part) = row.data.get(key) {
            parts.put(name.into(), part.clone());
        }
    }
    hash(parts.value())
}

/// The job `tidy_memory`: a bounded housekeeping without models. Closeness only proposes pairs to
/// read: it neither proves anything nor deletes evidence.
pub async fn tidy(store: &Store, payload: &JsValue, run: &dyn JobRun) -> Result<(), JobFailure> {
    let mut input = payload.to_serde();
    let author = input
        .as_object_mut()
        .and_then(|input| input.shift_remove("actor"))
        .map_or("undefined".to_owned(), |author| {
            to_text(&JsValue::from(&author))
        });
    let author = format!("worker:{author}");
    let input = TIDY.parse(Some(&input)).map_err(ContractError::from)?;
    let project = field(&input, "project_id").map(str::to_owned);
    let (db, clock) = (&store.context.db, &store.context.clock);
    let own = project.clone();
    let config = store
        .read(move |sql| {
            if let Some(project) = &own {
                require_writable(sql, project, Some("project"))?;
            }
            AiConfig::load(sql)
        })
        .await?;
    let model = config.embeddings_enabled.then_some(config.embedding_model);
    run.progress(value([
        ("source_title", js("Organización de la memoria")),
        ("stage", js("memory_maintenance")),
        ("provider", js("local")),
        ("model", js(model.clone())),
    ]))
    .await?;
    let own = project.clone();
    let rows = store
        .read(move |sql| {
            find(
                sql,
                "SELECT e.* FROM entities e WHERE e.data->>'agent_memory' IN (1,'true') AND \
                 COALESCE(e.data->>'memory_state','active')='active' AND ($1 IS NULL OR \
                 e.data->>'memory_project_id'=$1) ORDER BY \
                 COALESCE(e.data->>'memory_last_reviewed_at',''),e.created_at,e.id LIMIT 500",
                &[own.into()],
            )
        })
        .await?;

    let now = || hub_js::iso_string(clock.now_ms()).unwrap_or_default();
    let reviewed_at = now();
    let mut kept: HashMap<String, Entity> = HashMap::new();
    let mut tidied = Tidied {
        archived: Vec::new(),
        duplicates: 0,
    };
    let total = rows.len();
    for (at, row) in rows.into_iter().enumerate() {
        run.check()?;
        let mark = fingerprint(&row);
        let previous = kept.get(&mark).cloned();
        let until = row.data.string("memory_expires_at");
        let until = until.and_then(|until| parse_date(&until));
        let expired = until.is_some_and(|until| until <= clock.now_ms());
        let id = row.id.clone();
        if !row.data.truthy("memory_pinned") && (expired || previous.is_some()) {
            let (previous, author) = (previous.filter(|_| !expired), author.clone());
            let done = write(db, move |sql| {
                archive(sql, &row, previous.as_ref(), &author)
            });
            match done.await {
                Ok(()) => {
                    tidied.archived.push(id.clone());
                    tidied.duplicates += usize::from(!expired);
                }
                // Somebody changed it in the meantime.
                Err(Error::Refused(error)) if error.status == 409 => {}
                Err(error) => return Err(error.into()),
            }
        } else if previous.is_none() {
            kept.insert(mark, row);
        }
        // Neither the text that is indexed nor the date the edits compare moves.
        let query = "UPDATE entities SET data=jsonb_merge(data,\
                     json_object('memory_last_reviewed_at',$2)) WHERE id=$1";
        let saved = db.query(query, vec![id.into(), reviewed_at.as_str().into()]);
        saved.await.map_err(Error::from)?;
        run.progress(value([
            ("memories_reviewed", js(at + 1)),
            ("memories_total", js(total)),
            ("memories_archived", js(tidied.archived.len())),
            ("memory_duplicates", js(tidied.duplicates)),
        ]))
        .await?;
    }
    run.check()?;

    let finished_at = now();
    let result = write(db, move |sql| {
        close(
            sql,
            project.as_deref(),
            model.as_deref(),
            total,
            &tidied,
            &finished_at,
        )
    });
    run.progress(result.await?).await
}

/// Leaves the outcome where [`health`] reads it.
fn close(
    sql: &Transaction<'_>,
    project: Option<&str>,
    model: Option<&str>,
    reviewed: usize,
    tidied: &Tidied,
    finished_at: &str,
) -> Result<JsValue> {
    // The search looks at the current versions: the others keep their text and lose their vectors.
    let pruned = sql.query(
        "DELETE FROM embeddings WHERE fragment_id IN (SELECT f.id FROM fragments f JOIN versions v \
         ON v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE \
         f.version_id<>s.current_version_id AND ($1 IS NULL OR EXISTS(SELECT 1 FROM \
         fragment_projects fp WHERE fp.fragment_id=f.id AND fp.project_id=$1))) RETURNING \
         fragment_id",
        &[project.into()],
    )?;
    let related = match model {
        Some(model) => sql.query(
            "WITH candidates AS MATERIALIZED (SELECT e.id,e.title,e.updated_at,\
             e.data->>'memory_project_id' AS project,emb.embedding FROM entities e JOIN \
             entity_embeddings emb ON emb.entity_id=e.id AND emb.model=$2 AND \
             emb.content_hash=md5(memory_entity_text(e.title,e.data)) WHERE \
             e.data->>'agent_memory' IN (1,'true') AND \
             COALESCE(e.data->>'memory_state','active')='active' AND ($1 IS NULL OR \
             e.data->>'memory_project_id'=$1) ORDER BY e.updated_at DESC LIMIT 200), pairs AS \
             MATERIALIZED (SELECT a.id AS first_id,b.id AS second_id,a.title AS first_title,\
             b.title AS second_title,vec_distance(a.embedding,b.embedding) AS distance FROM \
             candidates a JOIN candidates b ON a.id<b.id AND a.project IS b.project) SELECT \
             *,1-distance AS similarity FROM pairs WHERE distance<0.12 ORDER BY \
             distance,first_id,second_id LIMIT 30",
            &[project.into(), model.into()],
        )?,
        None => Vec::new(),
    };
    let guidance = "Semantic pairs: read both memories and their evidence; similarity proves \
                    neither duplication nor contradiction. Correct via remember with the current \
                    expected_updated_at; archive via manage_memory. Originals and citations kept.";
    let result = value([
        ("stage", js("complete")),
        ("finished_at", js(finished_at)),
        ("memories_reviewed", js(reviewed)),
        ("memories_archived", js(tidied.archived.len())),
        ("memory_duplicates", js(tidied.duplicates)),
        ("historical_vectors_removed", js(pruned.len())),
        ("archived_ids", js(tidied.archived.clone())),
        ("related_memories", jsons(&related)?),
        ("guidance", js(guidance)),
    ]);
    sql.query(
        "INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET \
         value=excluded.value",
        &[key(project).into(), Param::Json(result.clone())],
    )?;
    Ok(result)
}
