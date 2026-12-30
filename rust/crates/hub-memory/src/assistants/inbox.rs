//! What waits for the owner, and the conversations held about it.

use hub_js::JsValue;
use hub_store::{Param, Transaction};

use super::cases::{case_by_id, present_case, recent_contract, recent_jira};
use crate::data::object;
use crate::error::Result;
use crate::sql::{count, json, jsons, one};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Attention,
    History,
    All,
}

impl View {
    fn name(self) -> &'static str {
        match self {
            Self::Attention => "attention",
            Self::History => "history",
            Self::All => "all",
        }
    }
}

/// Which cases a view lists. `now` is the verification time and `jira` whether Jira can be read.
pub struct Listing<'a> {
    pub project: Option<&'a str>,
    pub view: View,
    pub search: &'a str,
    pub now: &'a str,
    pub jira: bool,
}

impl Listing<'_> {
    fn params(&self) -> Vec<Param> {
        vec![
            self.project.map_or(Param::Null, Into::into),
            self.view.name().into(),
            self.search.into(),
            self.now.into(),
            self.jira.into(),
        ]
    }
}

fn current_source() -> String {
    format!(
        "(c.state<>'open' OR ((c.kind<>'jira' OR ($5=1 AND {}))
  AND (c.kind<>'contract' OR ($5=1 AND {}))))",
        recent_jira("$4", "c"),
        recent_contract("$4", "c")
    )
}

/// `$1` project, `$2` view, `$3` search text, `$4` verification time, `$5` Jira availability.
/// `dismissed` marks cases the model judged irrelevant; owner dismissals stay listed as history.
fn listed() -> String {
    format!(
        "coalesce(e.data->>'memory_state','')<>'archived' AND e.id NOT IN (SELECT project_id FROM archived_projects)
  AND ($2<>'attention' OR {}) AND ($1 IS NULL OR c.project_id=$1) AND coalesce(c.source->>'dismissed',0)=0
  AND ($2='all' OR (c.state IN ('open','uncertain','sending'))=($2='attention'))
  AND ($3='' OR ilike(c.title,'%'||$3||'%') OR ilike(c.reason,'%'||$3||'%') OR ilike(e.title,'%'||$3||'%'))",
        current_source()
    )
}

/// `weights` adds urgency per project, from the meetings ahead.
pub fn inbox(
    sql: &Transaction<'_>,
    listing: &Listing<'_>,
    weights: JsValue,
    limit: f64,
    offset: f64,
) -> Result<Vec<JsValue>> {
    let current = current_source();
    let query = format!(
        "SELECT c.*,e.title AS project_title,{current} AS current_source FROM assistant_cases c JOIN entities e ON e.id=c.project_id
      WHERE {}
      ORDER BY CASE WHEN state IN ('open','uncertain','sending') THEN 0 ELSE 1 END,
        (CASE WHEN {current} THEN c.score*10 ELSE 0 END + coalesce((SELECT value FROM json_each($8) WHERE key=c.project_id),0)
        + CASE WHEN c.kind='slack' AND c.source->>'question'=1 THEN 3 ELSE 0 END
        + CASE WHEN json_array_length(c.source,'$.downstream')>0 THEN 3 ELSE 0 END) DESC,c.updated_at DESC,c.id LIMIT $6 OFFSET $7",
        listed()
    );
    let mut params = listing.params();
    params.extend([limit.into(), offset.into(), Param::Json(weights)]);
    let rows = sql.query(&query, &params)?;
    rows.iter()
        .map(|row| Ok(present_case(json(row)?)))
        .collect()
}

/// Size of a view and of its urgency bands (8–10 and 5–7), independent of paging.
pub fn inbox_totals(sql: &Transaction<'_>, listing: &Listing<'_>) -> Result<JsValue> {
    let current = current_source();
    let query = format!(
        "SELECT count(*) AS total,coalesce(sum(c.score>=8 AND {current}),0) AS urgent,coalesce(sum((c.score BETWEEN 5 AND 7) AND {current}),0) AS important
      FROM assistant_cases c JOIN entities e ON e.id=c.project_id WHERE {}",
        listed()
    );
    let row = one(sql, &query, &listing.params())?;
    let total = |name| JsValue::Number(count(row.as_ref(), name));
    Ok(object([
        ("total", total("total")),
        ("urgent", total("urgent")),
        ("important", total("important")),
    ]))
}

/// The last 120 messages of a project or of one of its cases, oldest first.
pub fn conversation(
    sql: &Transaction<'_>,
    project: &str,
    case: Option<&str>,
    now: &str,
    jira: bool,
) -> Result<JsValue> {
    let query = "SELECT * FROM (SELECT * FROM assistant_messages WHERE project_id=$1 AND case_id IS $2 ORDER BY seq DESC LIMIT 120) ORDER BY seq";
    let case_param = case.map_or(Param::Null, Into::into);
    let messages = jsons(&sql.query(query, &[project.into(), case_param])?)?;
    let item = match case {
        Some(id) => case_by_id(sql, id, now, jira)?,
        None => JsValue::Null,
    };
    Ok(object([("messages", messages), ("item", item)]))
}
