//! Site and keys of Jira.

use std::sync::LazyLock;

use hub_contracts::error::check;
use hub_contracts::schema::{Schema, any, object, string};
use hub_js::JsValue;
use hub_store::Transaction;
use serde_json::{Value, json};

use crate::data::{js, object as value, string as text};
use crate::error::Result;
use crate::sql::{one, text as column};

fn cloud_site(value: &Value) -> Result<bool, &'static str> {
    Ok(value.as_str().is_some_and(|site| origin(site).is_some()))
}

fn origin(site: &str) -> Option<String> {
    let url = url::Url::parse(site).ok()?;
    let host = url.host_str()?;
    let plain = url.username().is_empty() && url.password().is_none() && url.port().is_none();
    (url.scheme() == "https" && host.ends_with(".atlassian.net") && plain)
        .then(|| format!("https://{host}"))
}

static SITE: LazyLock<Schema> = LazyLock::new(|| {
    string().trim().url().refine_with(
        cloud_site,
        "Se requiere un sitio de Jira Cloud (https://empresa.atlassian.net)",
    )
});

/// The origin of a Jira Cloud site.
pub fn site_url(value: &JsValue) -> Result<String> {
    let site = SITE.parse(Some(&value.to_serde()))?;
    let site = site.as_str().unwrap_or_default();
    Ok(origin(site).unwrap_or_else(|| site.to_owned()))
}

/// The site of a project, or the one of the settings.
pub fn effective_site(sql: &Transaction<'_>, project: Option<&JsValue>) -> Result<Option<String>> {
    if let Some(site) = text(project).filter(|site| !site.is_empty()) {
        return Ok(Some(site));
    }
    default_site(sql)
}

fn empty_or_cloud(value: &Value) -> Result<bool, &'static str> {
    Ok(match value {
        Value::Null => true,
        Value::String(site) => site.is_empty() || SITE.parse(Some(&json!(site))).is_ok(),
        _ => false,
    })
}

static SETTINGS: LazyLock<Schema> = LazyLock::new(|| {
    let site = any().refine_with(empty_or_cloud, "Invalid input");
    object(vec![("default_site_url", site)]).strict()
});

fn default_site(sql: &Transaction<'_>) -> Result<Option<String>> {
    let query = "SELECT value->>'default_site_url' AS site FROM settings WHERE key='jira'";
    let row = one(sql, query, &[])?;
    let site = row.as_ref().and_then(|row| row.text("site"));
    Ok(site.filter(|site| !site.is_empty()).map(str::to_owned))
}

fn stored(site: Option<String>) -> JsValue {
    value([("default_site_url", site.map_or(JsValue::Null, js))])
}

pub fn settings(sql: &Transaction<'_>) -> Result<JsValue> {
    Ok(stored(default_site(sql)?))
}

/// Saves the default site unless two projects would then share a key on one site. It has to run in
/// a write transaction.
pub fn save(sql: &Transaction<'_>, raw: Option<&JsValue>) -> Result<JsValue> {
    let mut input = raw.map(JsValue::to_serde);
    if let Some(Value::Object(fields)) = &mut input {
        // An absent key fails the same way as a value of another type.
        fields
            .entry("default_site_url")
            .or_insert(Value::Bool(false));
    }
    let parsed = SETTINGS.parse(input.as_ref())?;
    let site = parsed["default_site_url"]
        .as_str()
        .map(str::trim)
        .filter(|site| !site.is_empty())
        .map(|site| origin(site).unwrap_or_else(|| site.to_owned()));
    let query = "SELECT title,data->>'jira_project_key' AS key,\
                 COALESCE(NULLIF(data->>'jira_site_url',''),$1) AS site FROM entities \
                 WHERE kind='project' AND COALESCE(data->>'jira_project_key','')<>''";
    let projects = sql.query(query, &[site.clone().into()])?;
    for (index, project) in projects.iter().enumerate() {
        let (key, own) = (column(project, "key"), column(project, "site"));
        let conflict = projects[..index].iter().find(|other| {
            let theirs = column(other, "site");
            column(other, "key") == key && (theirs.is_empty() || own.is_empty() || theirs == own)
        });
        if let Some(conflict) = conflict {
            let message = format!(
                "El sitio predeterminado haría que «{}» y «{}» compartan la clave {key}. Configura \
                 un sitio propio en uno de esos proyectos.",
                column(conflict, "title"),
                column(project, "title"),
            );
            check(false, &message, 409)?;
        }
    }
    let saved = stored(site);
    sql.query(
        "INSERT INTO settings(key,value) VALUES('jira',$1) ON CONFLICT(key) DO UPDATE SET \
         value=excluded.value",
        &[hub_store::Param::Json(saved.clone())],
    )?;
    Ok(saved)
}
