//! The project of a source that has none: a model compares it with the ones there are.

use std::collections::HashSet;
use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::memory::trimmed;
use hub_contracts::schema::{Schema, array, object, one_of, string as text_schema};
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use regress::Regex;
use serde_json::{Value, json};

use crate::ai::Usage;
use crate::data::{Data, hash, head, js, new_id, object as value};
use crate::error::Result;
use crate::module::JobFailure;
use crate::projects::processing::{
    Source, Work, add_fact, lenient, link_plain, now, readable, strings,
};
use crate::projects::suggestions::assign_source;
use crate::sql::{count, flag, jsons, one, text, texts, write};

const KINDS: [&str; 2] = ["meeting", "document"];
const NO_PROJECT: &str = "none";
const AUTO_ASSIGNED: &str = "auto_assigned";

static VERDICT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("project_ref", text_schema().max(20)),
        ("confidence", one_of(&["high", "medium", "low"])),
        ("reason", text_schema().min(1).max(1600)),
        ("evidence_ids", array(text_schema().max(20)).max(8)),
        ("suggested_title", text_schema().max(200)),
        ("suggested_description", text_schema().max(800)),
    ])
    .strict()
});
static VERDICTS: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("verdicts", array(VERDICT.clone()).max(1))]).strict());
static REFERENCES: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\b([pf]\d+)\b").ok());

/// How the inference of a project ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Matched {
    outcome: &'static str,
    pub usage: Usage,
    /// What to tell of the project, when the model was asked.
    project: Option<Option<String>>,
}

impl Matched {
    fn skipped() -> Self {
        Self {
            outcome: "skipped",
            usage: Usage::default(),
            project: None,
        }
    }

    /// Whether the source has a project since now.
    pub fn assigned(&self) -> bool {
        self.outcome == AUTO_ASSIGNED
    }

    pub fn told(&self) -> JsValue {
        let mut told = Data::new(Some(&self.totals()));
        if let Some(project) = &self.project {
            told.set("project_id", project.clone());
        }
        told.into_value()
    }

    fn totals(&self) -> JsValue {
        value([
            ("project_inference", js(self.outcome)),
            ("project_input_tokens", js(self.usage.input_tokens)),
            ("project_output_tokens", js(self.usage.output_tokens)),
        ])
    }
}

/// A current source without a project, unless the person said it has none.
fn needs_project(sql: &Transaction<'_>, entity: &str) -> Result<bool> {
    let row = one(
        sql,
        "SELECT e.kind,e.data->>'project_decision' AS decision,EXISTS(SELECT 1 FROM links l WHERE \
         l.from_id=e.id AND l.type='project') AS linked,EXISTS(SELECT 1 FROM sources s JOIN \
         fragments f ON f.version_id=s.current_version_id JOIN fragment_projects fp ON \
         fp.fragment_id=f.id WHERE s.entity_id=e.id) AS assigned FROM entities e WHERE e.id=$1",
        &[entity.into()],
    )?;
    Ok(row.is_some_and(|row| {
        KINDS.contains(&text(&row, "kind").as_str())
            && row.text("decision") != Some("none")
            && !flag(&row, "linked")
            && !flag(&row, "assigned")
    }))
}

/// What the model compares with. The projects that stay in this computer are left out when it is
/// elsewhere.
fn projects(sql: &Transaction<'_>, remote: bool) -> Result<Vec<Row>> {
    Ok(sql.query(
        "SELECT p.id,p.title,p.data->>'description' AS description,p.data->>'status' AS \
         status,p.data->>'jira_project_key' AS jira_project_key,c.title AS company,(SELECT \
         json_group_array(r.title ORDER BY r.sort DESC) FROM (SELECT \
         s.title,COALESCE(s.data->>'occurred_at',s.created_at) AS sort FROM links l JOIN entities \
         s ON s.id=l.from_id WHERE l.to_id=p.id AND l.type='project' AND s.kind IN \
         ('meeting','document','issue') ORDER BY sort DESC LIMIT 6) r) AS \
         \"recent_sources:json\",(SELECT json_group_array(u.title ORDER BY u.n DESC,u.title) FROM \
         (SELECT person.title,count(*) AS n FROM links l JOIN links part ON part.from_id=l.from_id \
         AND part.type='participant' JOIN entities person ON person.id=part.to_id WHERE \
         l.to_id=p.id AND l.type='project' GROUP BY person.id,person.title ORDER BY n \
         DESC,person.title LIMIT 15) u) AS \"usual_people:json\" FROM entities p LEFT JOIN \
         entities c ON c.id=p.data->>'company_id' WHERE p.kind='project' AND p.data->>'merged_into' \
         IS NULL AND COALESCE(p.data->>'status','') NOT IN ('completed') AND (NOT $1 OR \
         COALESCE(p.data->>'remote_processing',1) NOT IN (0,'false')) ORDER BY p.updated_at DESC \
         LIMIT 150",
        &[Param::Bool(remote)],
    )?)
}

/// What the request is made of.
struct Context {
    projects: Vec<Row>,
    /// The projects of the other meetings of the same series in the calendar.
    series: HashSet<String>,
    people: Vec<Row>,
    facts: Vec<Row>,
    /// Of what the answer depends on.
    key: String,
}

/// `None` when there is nothing to ask, or it was already asked with the same projects.
fn context(
    sql: &Transaction<'_>,
    source: &Source,
    remote: bool,
    model: &str,
) -> Result<Option<Context>> {
    let entity: [Param; 1] = [source.entity.as_str().into()];
    if !needs_project(sql, &source.entity)? {
        return Ok(None);
    }
    let projects = projects(sql, remote)?;
    let compared = |row: &Row| {
        JsValue::Array(vec![
            js(text(row, "id")),
            js(text(row, "title")),
            js(row.text("description")),
        ])
    };
    let key = hash(&value([
        ("version", js(source.version.as_str())),
        (
            "projects",
            JsValue::Array(projects.iter().map(compared).collect()),
        ),
        ("model", js(model)),
    ]));
    let query = "SELECT metadata->>'project_inference_key' AS key FROM versions WHERE id=$1";
    let previous = one(sql, query, &[source.version.as_str().into()])?;
    if previous.is_some_and(|row| row.text("key") == Some(key.as_str())) {
        return Ok(None);
    }
    let series = sql.query(
        "SELECT DISTINCT pl.to_id AS project_id FROM links own JOIN entities event ON \
         event.id=own.to_id AND event.kind='event' AND event.data->>'recurrence_id' IS NOT NULL \
         JOIN entities sibling ON sibling.kind='event' AND \
         sibling.data->>'recurrence_id'=event.data->>'recurrence_id' JOIN links meeting ON \
         meeting.to_id=sibling.id AND meeting.type='calendar_event' JOIN links pl ON pl.from_id IN \
         (meeting.from_id,sibling.id) AND pl.type='project' WHERE own.from_id=$1 AND \
         own.type='calendar_event'",
        &entity,
    )?;
    let people = sql.query(
        "SELECT DISTINCT p.title,p.data->>'email' AS email FROM links l JOIN entities p ON \
         p.id=l.to_id WHERE l.from_id=$1 AND l.type='participant' ORDER BY p.title LIMIT 40",
        &entity,
    )?;
    let facts = sql.query(
        "SELECT f.data->>'category' AS category,f.data->>'text' AS text FROM links d JOIN \
         entities f ON f.id=d.from_id AND f.kind='fact' WHERE d.to_id=$1 AND d.type='derived_from' \
         AND f.data->>'category' IN ('summary','decision','commitment','finding','risk') ORDER BY \
         f.created_at LIMIT 25",
        &entity,
    )?;
    Ok(Some(Context {
        projects,
        series: texts(&series, "project_id").into_iter().collect(),
        people,
        facts,
        key,
    }))
}

/// The start of a meeting, where people introduce themselves, and some of the rest.
fn sample(rows: &[Row]) -> Vec<&Row> {
    const START: usize = 25;
    let rest = rows.len().saturating_sub(START);
    let mut picked: Vec<usize> = (0..rows.len().min(START)).collect();
    if rest > 0 {
        picked.extend((0..START).map(|part| START + part * rest / START));
    }
    picked.dedup();
    picked.into_iter().filter_map(|at| rows.get(at)).collect()
}

/// The place that a reference such as `p3` names.
fn place(reference: &str, letter: char) -> Option<usize> {
    let number: usize = reference.strip_prefix(letter)?.parse().ok()?;
    let at = number.checked_sub(1)?;
    (format!("{letter}{number}") == reference).then_some(at)
}

const INSTRUCTIONS: &str = "\
    Match this source (meeting or document) to an existing project by comparing its content with \
    each project. Exactly one verdict; project_ref: p1/p2/etc from the list, or \"none\" if none \
    fits. High confidence only on direct evidence: the project, its client or Jira key is named; \
    the recurring calendar series already belongs to it (same_calendar_series); or its usual \
    external people discuss the same work. Generic matches (same internal team, common topics, \
    similar name): medium or low. If several may fit, lower confidence. If none fits but it is \
    concrete work with a client or an initiative, suggest a short project name (suggested_title) \
    and a 1-2 sentence suggested_description; leave both empty for one-off meetings (1:1, social, \
    general organizational). evidence_ids: up to 5 supporting fragments f1/f2/etc. Write text \
    fields in neutral Spanish (no voseo); reason: evidence and doubts, readable names, no p1/f1 \
    codes.";

fn content(source: &Source, context: &Context, sample: &[&Row]) -> Result<JsValue> {
    let or_empty = |row: &Row, key: &str| js(row.text(key).unwrap_or_default());
    let project = |(at, row): (usize, &Row)| -> Result<JsValue> {
        let list =
            |key: &str| -> Result<JsValue> { Ok(row.json(key)?.cloned().unwrap_or(JsValue::Null)) };
        Ok(value([
            ("id", js(format!("p{}", at + 1))),
            ("title", js(text(row, "title"))),
            ("description", or_empty(row, "description")),
            ("company", or_empty(row, "company")),
            ("status", or_empty(row, "status")),
            ("jira_project_key", or_empty(row, "jira_project_key")),
            ("recent_sources", list("recent_sources")?),
            ("usual_people", list("usual_people")?),
            (
                "same_calendar_series",
                js(context.series.contains(&text(row, "id"))),
            ),
        ]))
    };
    let fragment = |(at, row): (usize, &&Row)| {
        value([
            ("id", js(format!("f{}", at + 1))),
            ("speaker", js(row.text("speaker_name"))),
            ("text", JsValue::String(head(&text(row, "text"), 500))),
        ])
    };
    let projects = context.projects.iter().enumerate().map(project);
    let fragments = sample.iter().enumerate().map(fragment).collect();
    Ok(value([
        (
            "source",
            value([
                ("title", js(source.title.as_str())),
                ("kind", js(source.kind.as_str())),
                ("occurred_at", source.occurred_at()),
                ("participants", jsons(&context.people)?),
            ]),
        ),
        ("extracted_facts", jsons(&context.facts)?),
        ("projects", JsValue::Array(projects.collect::<Result<_>>()?)),
        ("fragments", JsValue::Array(fragments)),
    ]))
}

/// What the model said, with the ids of what it named.
struct Verdict {
    /// Id and title.
    project: Option<(String, String)>,
    confidence: String,
    reason: String,
    evidence: Vec<String>,
    title: String,
    description: String,
    automatic: bool,
}

impl Verdict {
    /// Saves the proposal, and applies it when it needs nobody. `None` when the source got a
    /// project in the meantime.
    fn save(&self, sql: &Transaction<'_>, source: &Source, model: &str) -> Result<Option<()>> {
        let message = "La fuente cambió; vuelve a inferir su proyecto";
        source.check_current(sql, message)?;
        if !needs_project(sql, &source.entity)? {
            return Ok(None);
        }
        sql.query(
            "UPDATE entities SET \
             data=jsonb_merge(data,json_object('review_state','superseded')),updated_at=now() \
             WHERE kind='fact' AND data->>'category'='project_match' AND \
             data->>'source_entity_id'=$1 AND data->>'review_state'='pending'",
            &[source.entity.as_str().into()],
        )?;
        let said = match &self.project {
            Some((_, title)) => format!("{} → {title}", source.title),
            None => format!("{} no tiene proyecto", source.title),
        };
        let candidate = self.project.as_ref();
        let new = |text: &str| match candidate {
            Some(_) => js(""),
            None => js(trimmed(text)),
        };
        let automatic = |value: &str| js(self.automatic.then_some(value));
        let data = value([
            ("category", js("project_match")),
            ("text", js(said.as_str())),
            ("source_entity_id", js(source.entity.as_str())),
            ("source_title", js(source.title.as_str())),
            ("source_kind", js(source.kind.as_str())),
            (
                "candidate_project_id",
                js(candidate.map(|(id, _)| id.as_str())),
            ),
            (
                "candidate_project_title",
                js(candidate.map(|(_, title)| title.as_str())),
            ),
            ("confidence", js(self.confidence.as_str())),
            ("reason", js(self.reason.as_str())),
            ("suggested_title", new(&self.title)),
            ("suggested_description", new(&self.description)),
            (
                "review_state",
                js(if self.automatic {
                    "accepted"
                } else {
                    "pending"
                }),
            ),
            ("applied", automatic("auto")),
            ("reviewed_by", automatic("ai:auto")),
            ("source_version", js(source.version.as_str())),
            ("model", js(model)),
            ("prompt_version", js("project-v1")),
            ("stale", js(false)),
        ]);
        let id = new_id();
        let title = head(&said, 500).to_string_lossy();
        add_fact(sql, &id, title, data, &self.evidence)?;
        link_plain(sql, &id, &source.entity, "derived_from")?;
        if let Some((project, _)) = candidate.filter(|_| self.automatic) {
            let data = json!({
                "proposal_id": id,
                "confidence": self.confidence,
                "auto": true,
            });
            assign_source(sql, &source.entity, project, "ai:auto", &data)?;
        }
        Ok(Some(()))
    }
}

fn verdict(answer: &Value, context: &Context, sample: &[&Row], assigns: bool) -> Result<Verdict> {
    let (verdicts, _) = lenient(answer, "verdicts", &VERDICT);
    let project = |reference: &str| context.projects.get(place(reference, 'p')?);
    let fragment = |reference: &str| sample.get(place(reference, 'f')?);
    let known = |verdict: &Value| {
        let named = verdict["project_ref"].as_str().unwrap_or_default();
        named == NO_PROJECT || project(named).is_some()
    };
    let given = verdicts.into_iter().next().filter(known);
    let message = "El modelo no devolvió un veredicto de proyecto válido";
    let given = given.ok_or_else(|| ContractError::new(502, message))?;
    let field = |key: &str| given[key].as_str().unwrap_or_default().to_owned();
    let evidence: Vec<String> = strings(&given["evidence_ids"])
        .iter()
        .filter_map(|named| Some(text(fragment(named)?, "id")))
        .collect();
    let reason = readable(&field("reason"), &REFERENCES, |named| {
        let title = project(named).map(|row| text(row, "title"));
        let place = |row: &&Row| format!("fragmento #{}", count(Some(row), "ordinal") + 1.0);
        title.or_else(|| fragment(named).map(place))
    });
    let project = project(&field("project_ref"));
    let confidence = field("confidence");
    let sure = project.is_some() && !evidence.is_empty() && confidence == "high";
    Ok(Verdict {
        project: project.map(|row| (text(row, "id"), text(row, "title"))),
        automatic: sure && assigns,
        confidence,
        reason,
        evidence,
        title: field("suggested_title"),
        description: field("suggested_description"),
    })
}

/// Asks which project a source is of, if it has none.
pub(crate) async fn infer(
    work: Work<'_>,
    source: &Source,
    rows: &[Row],
) -> Result<Matched, JobFailure> {
    let Work {
        store, config, run, ..
    } = work;
    if rows.is_empty() {
        return Ok(Matched::skipped());
    }
    let (own, model) = (source.clone(), config.extraction_model.clone());
    let remote = config.extracts_remotely();
    let read = store.read(move |sql| context(sql, &own, remote, &model));
    let Some(context) = read.await? else {
        return Ok(Matched::skipped());
    };
    run.check()?;
    run.progress(value([
        ("stage", js("project_inference")),
        ("request_started_at", now()),
    ]))
    .await?;
    let sample = sample(rows);
    let content = content(source, &context, &sample)?;
    let given = work
        .extractor()
        .ask(INSTRUCTIONS, content, &VERDICTS)
        .await?;
    run.check()?;
    let verdict = verdict(&given.answer, &context, &sample, config.project_auto_assign)?;
    let outcome = match (&verdict.project, verdict.automatic) {
        (_, true) => AUTO_ASSIGNED,
        (Some(_), _) => "suggested",
        (None, _) => "no_project",
    };
    let assigned = verdict.project.as_ref().filter(|_| verdict.automatic);
    let assigned = assigned.map(|(id, _)| id.clone());
    let (own, model) = (source.clone(), given.usage.model.clone());
    let saved = write(&store.context.db, move |sql| {
        let saved = verdict.save(sql, &own, &model)?;
        sql.query(
            "UPDATE versions SET \
             metadata=jsonb_merge(metadata,json_object('project_inference_key',$2)) WHERE id=$1",
            &[own.version.as_str().into(), context.key.into()],
        )?;
        Ok(saved)
    });
    let saved = saved.await?;
    // The extraction that follows may fail, and the source already has its project.
    if saved.is_some() && assigned.is_some() {
        store.changed();
    }
    let matched = Matched {
        outcome: match saved {
            Some(()) => outcome,
            None => "skipped",
        },
        usage: given.usage,
        project: Some(assigned),
    };
    run.progress(matched.totals()).await?;
    Ok(matched)
}
