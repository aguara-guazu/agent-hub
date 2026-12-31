//! The cases of the inbox as they are shown, and the rules that keep them current.

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_store::Transaction;

use crate::data::{object, truthy};
use crate::error::Result;
use crate::sql::{json, one};

/// SQL condition: the Jira state behind the case `alias` was verified in the last 15 minutes.
pub fn recent_jira(now: &str, alias: &str) -> String {
    format!(
        "coalesce({alias}.source->>'jira_verification','')='verified' AND EXISTS(
  SELECT 1 FROM assistant_source_cursors j JOIN entities p ON p.id=j.project_id
  JOIN assistant_profiles profile ON profile.project_id=j.project_id
  WHERE j.project_id={alias}.project_id AND j.source_key='jira/verified'
  AND (profile.config->>'jira_assignee_scope'='project' OR nullif(profile.config->>'jira_owner','')={alias}.source->>'assignee_account_id')
  AND ({alias}.source->>'jira_scope_key' IS NULL OR (p.data->>'jira_project_key'={alias}.source->>'jira_scope_key'
    AND coalesce(nullif(p.data->>'jira_site_url',''),(SELECT value->>'default_site_url' FROM settings WHERE key='jira'),
      {alias}.source->>'jira_scope_site')={alias}.source->>'jira_scope_site'))
  AND (julianday({now})-julianday(j.scanned_at))*1440 BETWEEN 0 AND 15)"
    )
}

/// SQL condition: the contract behind the case `alias` was verified in the last hour.
pub fn recent_contract(now: &str, alias: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM entities np, json_each(np.data,'$.notion_contracts.items') nc
  WHERE np.id={alias}.project_id AND np.data->>'$.notion_contracts.status'='verified' AND nc.value->>'id'={alias}.source->>'contract_id'
  AND {alias}.source->>'due_at'=CASE WHEN {alias}.source_key LIKE '%/start' THEN nc.value->>'start'
    ELSE coalesce(nc.value->>'closed',nc.value->>'extension',nc.value->>'end') END
  AND (julianday({now})-julianday(np.data->>'$.notion_contracts.verified_at'))*1440 BETWEEN 0 AND 60)"
    )
}

/// Drops the contracts of one project, or of all of them, and closes their open cases.
pub fn forget_contracts(sql: &Transaction<'_>, project: Option<&str>) -> Result<()> {
    let project = [project.map_or(hub_store::Param::Null, Into::into)];
    sql.query(
        "UPDATE entities SET data=json_remove(data,'$.notion_contracts') WHERE kind='project' AND json_type(data,'$.notion_contracts') IS NOT NULL AND ($1 IS NULL OR id=$1)",
        &project,
    )?;
    sql.query(
        "UPDATE assistant_cases SET state='closed',fingerprint='',revision=revision+1,updated_at=now() WHERE kind='contract' AND state='open' AND ($1 IS NULL OR project_id=$1)",
        &project,
    )?;
    sql.query(
        "UPDATE assistant_work SET state='cancelled',updated_at=now() WHERE state IN ('queued','running','paused','blocked')
    AND (request_key LIKE 'attention/%' OR request_key LIKE 'child/%') AND case_id IN(SELECT id FROM assistant_cases WHERE kind='contract' AND ($1 IS NULL OR project_id=$1))",
        &project,
    )?;
    Ok(())
}

/// A case whose source is no longer confirmed keeps its identity and loses what it asserted.
pub fn present_case(row: JsValue) -> JsValue {
    let JsValue::Object(mut entries) = row else {
        return row;
    };
    let mut current = false;
    entries.retain(|(name, value)| {
        let keep = name.to_string_lossy() != "current_source";
        if !keep {
            current = truthy(Some(value));
        }
        keep
    });
    let item = JsValue::Object(entries);
    let is = |key: &str, value: &str| item.get(key).and_then(text).as_deref() == Some(value);
    if current || !is("state", "open") {
        return item;
    }
    let source = item.get("source");
    let field = |key: &'static str| source.and_then(|s| s.get(key)).map(|v| (key, v.clone()));
    let (source, reason) = if is("kind", "contract") {
        let kept: Vec<_> = field("url").into_iter().collect();
        let reason = "Pendiente de confirmar el contrato del área en Notion.";
        (kept, text_value(reason))
    } else if is("kind", "jira") {
        let mut kept: Vec<_> = ["url", "issue_key", "task_id", "remote"]
            .into_iter()
            .filter_map(field)
            .collect();
        kept.push(("jira_verification", text_value("unavailable")));
        let unavailable = source
            .and_then(|s| s.get("jira_verification"))
            .and_then(text)
            .as_deref()
            == Some("unavailable");
        let reason = match item.get("reason") {
            Some(reason) if unavailable => reason.clone(),
            _ => text_value("Pendiente de confirmar el estado actual en Jira."),
        };
        (kept, reason)
    } else {
        return item;
    };
    let source = JsValue::Object(source.into_iter().map(|(k, v)| (k.into(), v)).collect());
    let changed = object([
        ("score", JsValue::Number(0.0)),
        ("draft", JsValue::Null),
        ("evidence", JsValue::Array(Vec::new())),
        ("reason", reason),
        ("source", source),
    ]);
    overlaid(item, &changed)
}

fn text(value: &JsValue) -> Option<String> {
    Some(value.as_str_units()?.to_string_lossy())
}

fn text_value(value: &str) -> JsValue {
    JsValue::String(value.into())
}

/// `{...item, ...changed}` for keys the item already has.
fn overlaid(item: JsValue, changed: &JsValue) -> JsValue {
    let JsValue::Object(mut entries) = item else {
        return item;
    };
    for (name, value) in &mut entries {
        if let Some(new) = changed.get(&name.to_string_lossy()) {
            *value = new.clone();
        }
    }
    JsValue::Object(entries)
}

/// One case by its identifier.
pub fn case_by_id(sql: &Transaction<'_>, id: &str, now: &str, jira: bool) -> Result<JsValue> {
    let query = format!(
        "SELECT c.*,($3=1 AND CASE WHEN kind='contract' THEN {} ELSE {} END) AS current_source FROM assistant_cases c WHERE c.id=$1",
        recent_contract("$2", "c"),
        recent_jira("$2", "c")
    );
    let row = one(sql, &query, &[id.into(), now.into(), jira.into()])?
        .ok_or_else(|| ContractError::new(404, "El asunto no existe"))?;
    Ok(present_case(json(&row)?))
}
