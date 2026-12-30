//! The title, the identifier and the summary of a file that came without them.

use std::sync::LazyLock;

use hub_contracts::memory::trimmed;
use hub_contracts::schema::{Schema, object, string as text_schema};
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};

use crate::data::{Data, head, js, object as value};
use crate::error::Result;
use crate::module::JobFailure;
use crate::projects::entities::audit;
use crate::projects::people::normalize_name;
use crate::projects::processing::{Source, Work, now};
use crate::sql::{exists, one, text, write};

/// What follows rarely changes a title or a summary.
const CONTENT: usize = 18_000;
const IDENTIFIER: usize = 100;

static DESCRIPTION: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("title", text_schema().trim().min(1).max(200)),
        ("identifier", text_schema().trim().min(1).max(200)),
        ("summary", text_schema().trim().max(1200)),
    ])
    .strict()
});

const INSTRUCTIONS: &str = "\
    Describe the source from its content. title: short, specific, recognizable in a list; no file \
    extension or upload dates. identifier: stable, readable lowercase kebab-case, no spaces or \
    accents; a date only if the content states one. summary: 1-3 sentences on what it is, its \
    topic and purpose; invent nothing absent from the content.";

/// Lowercase words without accents, joined by dashes.
fn slug(value: &str) -> String {
    let slug = normalize_name(value).replace(' ', "-");
    cut(&slug, IDENTIFIER).trim_end_matches('-').to_owned()
}

/// `slug` is ASCII.
fn cut(slug: &str, length: usize) -> &str {
    slug.get(..length).unwrap_or(slug)
}

/// `None` when the source keeps its content here or has none to read.
fn content(sql: &Transaction<'_>, source: &Source, remote: bool) -> Result<Option<Vec<Row>>> {
    let private = exists(
        sql,
        "SELECT id FROM entities WHERE kind='project' AND (data->>'remote_processing') IN \
         (0,'false') AND id IN(SELECT to_id FROM links WHERE from_id=$1 AND type='project')",
        &[source.entity.as_str().into()],
    )?;
    if remote && (source.is_private() || private) {
        return Ok(None);
    }
    let query = "SELECT text,metadata FROM fragments WHERE version_id=$1 ORDER BY ordinal";
    Ok(Some(sql.query(query, &[source.version.as_str().into()])?))
}

struct Described {
    title: String,
    identifier: String,
    summary: String,
    model: String,
}

impl Described {
    /// Returns the identifier it got. `None` when another version took its place or it was already
    /// described.
    fn save(&self, sql: &Transaction<'_>, source: &Source) -> Result<Option<String>> {
        let row = one(
            sql,
            "SELECT s.current_version_id,s.external_id,e.title,e.data FROM sources s JOIN entities \
             e ON e.id=s.entity_id WHERE s.id=$1",
            &[source.id.as_str().into()],
        )?;
        let Some(row) = row else {
            return Ok(None);
        };
        let data = Data::new(row.json("data")?);
        let current = row.text("current_version_id") == Some(source.version.as_str());
        if !current || data.truthy("inferred_metadata") {
            return Ok(None);
        }
        // An inferred identifier never joins two sources.
        let mut identifier = self.identifier.clone();
        let mut suffix = 2;
        while exists(
            sql,
            "SELECT 1 FROM sources WHERE provider=$1 AND account=$2 AND external_id=$3 AND id<>$4",
            &[
                source.provider.as_str().into(),
                source.account.as_str().into(),
                identifier.as_str().into(),
                source.id.as_str().into(),
            ],
        )? {
            let tail = format!("-{suffix}");
            identifier = cut(&self.identifier, IDENTIFIER - tail.len()).to_owned() + &tail;
            suffix += 1;
        }
        let previous = text(&row, "external_id");
        let title = text(&row, "title");
        let own = [Some(&JsValue::Bool(true)), Some(&JsValue::Number(1.0))];
        let manual = own.contains(&data.get("manual_title"));
        let inferred = value([
            ("title", js(self.title.as_str())),
            ("external_id", js(identifier.as_str())),
            ("summary", js(self.summary.as_str())),
            ("previous_external_id", js(previous.as_str())),
            ("version_id", js(source.version.as_str())),
            ("model", js(self.model.as_str())),
            ("inferred_at", now()),
        ]);
        let query = "UPDATE sources SET external_id=$2 WHERE id=$1";
        let params = [source.id.as_str().into(), identifier.as_str().into()];
        sql.query(query, &params)?;
        let mut patch = Data::default();
        patch.put("inferred_metadata".into(), inferred.clone());
        if !data.truthy("description") {
            patch.set("description", self.summary.as_str());
        }
        let kept = if manual { &title } else { &self.title };
        sql.query(
            "UPDATE entities SET title=$2,data=jsonb_merge(data,$3),updated_at=clock_timestamp() \
             WHERE id=$1",
            &[
                source.entity.as_str().into(),
                kept.as_str().into(),
                Param::Json(patch.into_value()),
            ],
        )?;
        let before = value([("title", js(title.as_str())), ("external_id", js(previous))]);
        let (action, actor) = ("metadata.inferred", "worker:inference");
        audit(sql, &source.entity, action, actor, before, inferred)?;
        Ok(Some(identifier))
    }
}

/// Describes the source of `version` once: what comes later keeps it, and a title the person wrote
/// is never replaced.
pub(crate) async fn describe(work: Work<'_>, version: &str) -> Result<(), JobFailure> {
    let Work {
        store, config, run, ..
    } = work;
    let own = version.to_owned();
    let source = store.read(move |sql| Source::load(sql, &own)).await?;
    let skipped = |reason: &str| run.progress(value([("skipped", js(reason))]));
    let Some(source) = source else {
        return skipped("historical_version").await;
    };
    let asked = source.data.get("infer_metadata") == Some(&JsValue::Bool(true));
    if !asked || source.data.truthy("inferred_metadata") {
        return skipped("already_inferred").await;
    }
    run.progress(value([
        ("entity_id", js(source.entity.as_str())),
        ("source_title", js(source.title.as_str())),
        ("version_id", js(version)),
        ("provider", js(config.extraction.as_str())),
        ("model", js(config.extraction_model.as_str())),
        ("stage", js("metadata_inference")),
    ]))
    .await?;
    let complete = |state: &str| {
        run.progress(value([
            ("stage", js("complete")),
            ("metadata_inference", js(state)),
        ]))
    };
    if config.extraction_model.is_empty() || config.extraction == "disabled" {
        return complete("not_configured").await;
    }
    let (own, remote) = (source.clone(), config.extracts_remotely());
    let read = store.read(move |sql| content(sql, &own, remote)).await?;
    let read = read.filter(|_| !remote || config.remote_processing_enabled);
    let Some(rows) = read else {
        return complete("disabled_for_source").await;
    };
    let mut said = Vec::new();
    for row in &rows {
        let metadata = Data::new(row.json("metadata").map_err(crate::Error::from)?);
        if metadata.get("annotation") != Some(&JsValue::Bool(true)) {
            said.push(text(row, "text"));
        }
    }
    let content = head(&said.join("\n"), CONTENT);
    if trimmed(&content.to_string_lossy()).is_empty() {
        return complete("no_content").await;
    }
    let file = source.data.get("attachment");
    let file = file.and_then(|file| file.get("filename")).cloned();
    let content = value([
        ("filename", file.unwrap_or(JsValue::Null)),
        ("kind", js(source.kind.as_str())),
        ("occurred_at", source.occurred_at()),
        ("content", JsValue::String(content)),
    ]);
    let asked = work.extractor();
    let given = asked.ask(INSTRUCTIONS, content, &DESCRIPTION).await?;
    run.check()?;
    let answer = DESCRIPTION.parse(Some(&given.answer));
    let answer = answer.map_err(crate::Error::from)?;
    let field = |key: &str| answer[key].as_str().unwrap_or_default().to_owned();
    let title = field("title");
    let named = [field("identifier"), title.clone()].map(|name| slug(&name));
    let named = named.into_iter().find(|slug| !slug.is_empty());
    let described = Described {
        identifier: named.unwrap_or_else(|| format!("fuente-{}", cut(&source.id, 8))),
        summary: field("summary"),
        model: given.usage.model.clone(),
        title: title.clone(),
    };
    let save = move |sql: &Transaction<'_>| described.save(sql, &source);
    let applied = write(&store.context.db, save).await?;
    let mut done = Data::default();
    done.set("stage", "complete");
    let state = if applied.is_some() {
        "applied"
    } else {
        "superseded"
    };
    done.set("metadata_inference", state);
    if let Some(identifier) = applied {
        done.set("inferred_title", title);
        done.set("inferred_external_id", identifier);
    }
    done.set("input_tokens", given.usage.input_tokens);
    done.set("output_tokens", given.usage.output_tokens);
    done.set("model", given.usage.model);
    run.progress(done.into_value()).await
}
