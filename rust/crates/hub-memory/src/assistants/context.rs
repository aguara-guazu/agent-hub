//! What the assistant may send to a model.

use std::sync::LazyLock;

use hub_js::{JsString, JsValue};
use hub_store::{Param, Row, Transaction};
use regress::Regex;
use serde_json::json;

use super::attention::Exclude;
use crate::ai::QueryVectors;
use crate::data::{head, js, list, object, string, to_text, truthy};
use crate::error::Result;
use crate::module::Scope;
use crate::projects::search::search;
use crate::sql::{exists, json as row_json, text as column};
use crate::store::Store;

const STOPWORDS: &str = "para sobre como esta esto este tiene donde cuando hola favor algo gracias alguna puedo podemos quien ante esto pueden hace somos hace about please with your from this that tiene tengo";
const TERMS: usize = 12;

/// The distinct words of a text worth searching for.
pub fn terms(text: &str) -> Vec<String> {
    static PATTERN: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"[\p{L}\d]+-\d+|[\p{L}\d]{3,}", "gu").ok());
    let lower = text.to_lowercase();
    let mut found: Vec<String> = Vec::new();
    let matches = PATTERN.iter().flat_map(|p| p.find_iter(&lower));
    for word in matches.filter_map(|m| lower.get(m.range())) {
        if !STOPWORDS.split(' ').any(|s| s == word) && !found.iter().any(|w| w == word) {
            found.push(word.to_owned());
        }
    }
    found.truncate(TERMS);
    found
}

/// A conversation can quote older turns, including material whose sharing preference changed.
pub fn history_allows_remote(sql: &Transaction<'_>, project: &str) -> Result<bool> {
    let query = "SELECT 1 WHERE EXISTS(SELECT 1 FROM entities WHERE id=$1 AND data->>'remote_processing' IN (0,'false'))
    OR EXISTS(SELECT 1 FROM entities e JOIN links l ON l.from_id=e.id
    WHERE l.to_id=$1 AND l.type='project' AND (e.data->>'remote_processing' IN (0,'false') OR EXISTS(
      SELECT 1 FROM links d JOIN entities other ON other.id=d.to_id WHERE d.from_id=e.id AND d.type IN ('project','derived_from') AND other.data->>'remote_processing' IN (0,'false'))))
    OR EXISTS(SELECT 1 FROM connectors c,json_each(c.project_ids) p WHERE p.value=$1 AND c.config->>'remote_processing' IN (0,'false'))
    OR EXISTS(SELECT 1 FROM assistant_cases c WHERE c.project_id=$1 AND (c.source->>'remote'=0 OR EXISTS(SELECT 1 FROM json_each(c.evidence) ev WHERE ev.value->>'remote'=0)))
    OR EXISTS(SELECT 1 FROM assistant_messages m,json_each(m.evidence) ev WHERE m.project_id=$1 AND ev.value->>'remote'=0)";
    Ok(!exists(sql, query, &[project.into()])?)
}

const FRAGMENTS: usize = 12;
const EXCERPT_UNITS: usize = 1500;
const PRIVATE_SOURCE: &str = "(COALESCE(e.data->>'remote_processing' IN (0,'false'),0)
  OR EXISTS(SELECT 1 FROM connectors c WHERE c.id=s.connector_id AND c.config->>'remote_processing' IN (0,'false'))
  OR EXISTS(SELECT 1 FROM links l JOIN entities p ON p.id=l.to_id WHERE l.from_id=e.id AND l.type='project' AND p.data->>'remote_processing' IN (0,'false'))
  OR EXISTS(SELECT 1 FROM fragment_projects fp JOIN entities p ON p.id=fp.project_id WHERE fp.fragment_id=f.id AND p.data->>'remote_processing' IN (0,'false'))
  OR EXISTS(SELECT 1 FROM links l JOIN entities origin ON origin.id=l.to_id WHERE l.from_id=e.id AND l.type='derived_from' AND origin.data->>'remote_processing' IN (0,'false')))";

fn evidence(
    id: String,
    title: JsValue,
    text: JsValue,
    at: JsValue,
    remote: bool,
    url: JsValue,
) -> JsValue {
    object([
        ("id", js(id)),
        ("title", title),
        ("text", text),
        ("at", at),
        ("remote", JsValue::Bool(remote)),
        ("url", url),
    ])
}

/// What the words of a question are matched against, besides the fragments found.
struct Question {
    project: String,
    words: Vec<String>,
    ids: Vec<String>,
    exclude: Exclude,
}

/// The current, attributable evidence of a project about a text. A thread is left out, so that it
/// does not corroborate its own question.
pub async fn retrieve(
    store: &Store,
    queries: &QueryVectors,
    project: &str,
    text: &str,
    exclude: Exclude,
) -> Result<Vec<JsValue>> {
    let words = terms(text);
    if words.is_empty() {
        return Ok(Vec::new());
    }
    let input = json!({
        "project_id": project,
        "query": words.join(" OR "),
        "mode": "text",
        "unassigned": false,
        "limit": 36,
        "offset": 0,
    });
    let matches = search(store, queries, input, Scope::default()).await?;
    let ids = match matches.get("items") {
        Some(JsValue::Array(items)) => items
            .iter()
            .filter_map(|item| string(item.get("id")))
            .collect(),
        _ => Vec::new(),
    };
    let question = Question {
        project: project.to_owned(),
        words,
        ids,
        exclude,
    };
    store
        .read(move |sql| {
            let mut found = fragments(sql, &question)?;
            found.extend(reviews(sql, &question)?);
            found.extend(records(sql, &question)?);
            found.extend(tasks(sql, &question)?);
            Ok(found)
        })
        .await
}

fn thread(exclude: &Exclude) -> [Param; 2] {
    let or_none = |value: &Option<String>| Param::from(value.as_deref().unwrap_or("-"));
    [or_none(&exclude.channel), or_none(&exclude.root)]
}

fn number(flag: bool) -> Param {
    Param::Number(f64::from(u8::from(flag)))
}

fn field(row: &JsValue, name: &str) -> JsValue {
    row.get(name).cloned().unwrap_or(JsValue::Null)
}

fn cut(row: &Row, name: &str) -> JsString {
    head(&column(row, name), EXCERPT_UNITS)
}

fn fragments(sql: &Transaction<'_>, question: &Question) -> Result<Vec<JsValue>> {
    let query = format!(
        "SELECT f.id,f.text,e.title,e.kind,e.id AS entity_id,f.version_id,
    COALESCE(f.start_time,e.data->>'occurred_at',v.created_at) AS at,{PRIVATE_SOURCE} AS private
    FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON s.current_version_id=f.version_id AND s.status='active'
    JOIN entities e ON e.id=s.entity_id WHERE f.id IN (SELECT value FROM json_each($1))
    AND EXISTS (SELECT 1 FROM fragment_projects fp WHERE fp.fragment_id=f.id AND fp.project_id=$2)
    AND ($5=0 OR (s.provider<>'jira' AND e.kind<>'issue'))
    AND NOT (s.provider='slack' AND COALESCE(e.data->>'channel','')=$3 AND COALESCE(e.data->>'thread_ts','')=$4)
    AND COALESCE(e.data->>'review_state','') NOT IN ('pending','rejected','superseded') AND COALESCE(e.data->>'stale',0) NOT IN (1,'true')
    AND COALESCE(e.data->>'memory_state','') <> 'archived'"
    );
    let [channel, root] = thread(&question.exclude);
    let params = [
        list(&question.ids),
        question.project.as_str().into(),
        channel,
        root,
        number(question.exclude.jira),
    ];
    let mut rows = sql.query(&query, &params)?;
    rows.sort_by_key(|row| {
        let id = column(row, "id");
        question.ids.iter().position(|known| *known == id)
    });
    rows.iter()
        .take(FRAGMENTS)
        .map(|row| {
            let id = column(row, "id");
            let url = format!(
                "/#/memory/entities/{}?version={}&fragment={id}",
                column(row, "entity_id"),
                column(row, "version_id"),
            );
            let values = row_json(row)?;
            Ok(evidence(
                id,
                field(&values, "title"),
                JsValue::String(cut(row, "text")),
                field(&values, "at"),
                !truthy(values.get("private")),
                js(url),
            ))
        })
        .collect()
}

fn reviews(sql: &Transaction<'_>, question: &Question) -> Result<Vec<JsValue>> {
    let query = "SELECT id,title,reason,source FROM assistant_cases WHERE project_id=$1 AND kind='pr' AND state='open'
    AND source_key<>$3 AND EXISTS(SELECT 1 FROM json_each($2) WHERE instr(lower(title || ' ' || (source->>'text')),value)>0)
    ORDER BY source->>'at' DESC,id LIMIT 4";
    let params = [
        question.project.as_str().into(),
        list(&question.words),
        question.exclude.key.as_deref().unwrap_or_default().into(),
    ];
    let rows = sql.query(query, &params)?;
    rows.iter()
        .map(|row| {
            let values = row_json(row)?;
            let source = field(&values, "source");
            let from = |name: &str| field(&source, name);
            let sha = source.get("sha").map_or("undefined".to_owned(), to_text);
            let text = format!("{} · {sha}", column(row, "reason"));
            Ok(object([
                ("id", js(format!("pr/{}", column(row, "id")))),
                ("title", field(&values, "title")),
                ("text", js(text)),
                ("url", from("url")),
                ("at", from("at")),
                ("remote", JsValue::Bool(true)),
            ]))
        })
        .collect()
}

fn records(sql: &Transaction<'_>, question: &Question) -> Result<Vec<JsValue>> {
    let query = "SELECT e.id,e.title,substr(e.data->>'text',1,1500) AS text,e.updated_at,
    (coalesce(e.data->>'remote_processing' IN (0,'false'),0) OR EXISTS(SELECT 1 FROM links l JOIN entities other ON other.id=l.to_id
      WHERE l.from_id=e.id AND l.type IN ('derived_from','project') AND other.data->>'remote_processing' IN (0,'false'))) AS private
    FROM entities e JOIN links l ON l.from_id=e.id AND l.type='project' AND l.to_id=$1
    WHERE e.kind IN ('fact','note') AND coalesce(l.data->>'proposed',0)=0 AND coalesce(e.data->>'stale',0) NOT IN (1,'true')
    AND coalesce(e.data->>'review_state','') NOT IN ('pending','rejected','superseded') AND coalesce(e.data->>'memory_state','')<>'archived'
    AND NOT EXISTS(SELECT 1 FROM links d JOIN sources origin ON origin.entity_id=d.to_id JOIN entities orig ON orig.id=origin.entity_id
      WHERE d.from_id=e.id AND d.type='derived_from' AND (origin.status<>'active' OR ($5=1 AND (origin.provider='jira' OR orig.kind='issue')) OR (origin.provider='slack' AND orig.data->>'channel'=$3 AND orig.data->>'thread_ts'=$4)))
    AND EXISTS(SELECT 1 FROM json_each($2) WHERE instr(lower(e.title || ' ' || coalesce(e.data->>'text','')),value)>0)
    ORDER BY e.updated_at DESC,e.id LIMIT 8";
    let [channel, root] = thread(&question.exclude);
    let params = [
        question.project.as_str().into(),
        list(&question.words),
        channel,
        root,
        number(question.exclude.jira),
    ];
    let rows = sql.query(query, &params)?;
    rows.iter()
        .map(|row| {
            let id = column(row, "id");
            let values = row_json(row)?;
            let title = field(&values, "title");
            let text = match values.get("text") {
                value if truthy(value) => field(&values, "text"),
                _ => title.clone(),
            };
            let url = js(format!("/#/memory/entities/{id}"));
            Ok(evidence(
                id,
                title,
                text,
                field(&values, "updated_at"),
                !truthy(values.get("private")),
                url,
            ))
        })
        .collect()
}

fn tasks(sql: &Transaction<'_>, question: &Question) -> Result<Vec<JsValue>> {
    let query = "SELECT t.id,t.title,t.external_key,t.status,t.updated_at,t.due_at,EXISTS(
      SELECT 1 FROM entities e LEFT JOIN sources s ON s.entity_id=e.id LEFT JOIN connectors c ON c.id=s.connector_id
      WHERE (e.id=t.source_entity_id OR (e.kind='issue' AND e.data->>'key'=t.external_key AND EXISTS(
        SELECT 1 FROM links l WHERE l.from_id=e.id AND l.to_id=t.project_id AND l.type='project')))
      AND (e.data->>'remote_processing' IN (0,'false') OR c.config->>'remote_processing' IN (0,'false') OR EXISTS(
        SELECT 1 FROM links l JOIN entities p ON p.id=l.to_id WHERE l.from_id=e.id AND l.type='project' AND p.data->>'remote_processing' IN (0,'false')))) AS private FROM tasks t
    WHERE project_id=$1 AND ($3=0 OR t.kind<>'jira') AND EXISTS (SELECT 1 FROM json_each($2) WHERE instr(lower(COALESCE(external_key,'') || ' ' || title),value)>0)
    ORDER BY updated_at DESC LIMIT 6";
    let params = [
        question.project.as_str().into(),
        list(&question.words),
        number(question.exclude.jira),
    ];
    let rows = sql.query(query, &params)?;
    let url = format!("/#/projects/{}?tab=tareas", question.project);
    rows.iter()
        .map(|row| {
            let values = row_json(row)?;
            let title = match values.get("external_key") {
                value if truthy(value) => field(&values, "external_key"),
                _ => field(&values, "title"),
            };
            let parts: Vec<String> = ["title", "status", "due_at"]
                .iter()
                .filter_map(|name| values.get(name))
                .filter(|value| truthy(Some(value)))
                .map(to_text)
                .collect();
            Ok(evidence(
                format!("task/{}", column(row, "id")),
                title,
                js(parts.join(" · ")),
                field(&values, "updated_at"),
                !truthy(values.get("private")),
                js(url.as_str()),
            ))
        })
        .collect()
}
