//! Site and keys of Jira.

use std::sync::LazyLock;

use hub_contracts::schema::{Schema, string};
use hub_js::JsValue;
use hub_store::Transaction;
use serde_json::Value;

use crate::data::string as text;
use crate::error::Result;
use crate::sql::one;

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
    let query = "SELECT value->>'default_site_url' AS site FROM settings WHERE key='jira'";
    let row = one(sql, query, &[])?;
    let site = row.as_ref().and_then(|row| row.text("site"));
    Ok(site.filter(|site| !site.is_empty()).map(str::to_owned))
}
