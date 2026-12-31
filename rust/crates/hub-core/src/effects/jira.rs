//! What is read of Jira before writing on it.

use std::sync::LazyLock;

use hub_gateway::runtime::result_text;
use hub_js::{JsValue, parse};
use hub_memory::data::{js, object, string};
use regress::Regex;
use url::Url;

use super::tools::{EffectTools, ToolFailure};

pub const USER_INFO: &str = "atlassianUserInfo";
pub const RESOURCES: &str = "getAccessibleAtlassianResources";
pub const GET_ISSUE: &str = "getJiraIssue";

#[allow(clippy::expect_used)]
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern")
}

pub static ISSUE_KEY: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Z][A-Z0-9_]*-\d+$"));
pub static ACCOUNT_ID: LazyLock<Regex> = LazyLock::new(|| regex("^[A-Za-z0-9:_-]{1,128}$"));

/// Why nothing was written: a reading that fails leaves the effect undone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    ToolOff,
    ReadFailed,
    ReadToolError,
    ReadUnparsed,
    SiteUnknown,
}

/// The answer of a tool that only reads, which is an object or a list.
pub async fn read(
    tools: &dyn EffectTools,
    tool: &str,
    arguments: JsValue,
) -> Result<JsValue, Rejected> {
    let result = tools
        .call(tool, arguments)
        .await
        .map_err(|failure| match failure {
            ToolFailure::Denied => Rejected::ToolOff,
            ToolFailure::Failed => Rejected::ReadFailed,
        })?;
    if result.is_error {
        return Err(Rejected::ReadToolError);
    }
    let text = result_text(&result);
    let data = result.structured_content.or_else(|| parse(&text).ok());
    data.filter(|data| matches!(data, JsValue::Object(_) | JsValue::Array(_)))
        .ok_or(Rejected::ReadUnparsed)
}

/// `https://<site>.atlassian.net` written exactly so, without credentials or port.
fn site_origin(address: Option<&JsValue>) -> Option<String> {
    let raw = string(address)?;
    let url = Url::parse(&raw).ok()?;
    let plain = url.scheme() == "https"
        && url.host_str()?.ends_with(".atlassian.net")
        && url.port().is_none()
        && url.origin().ascii_serialization() == raw;
    plain.then_some(raw)
}

/// The site to write on: that of the effect, or else the only one of Jira the account reaches.
pub async fn resolve_site(
    tools: &dyn EffectTools,
    wanted: Option<&str>,
) -> Result<String, Rejected> {
    if let Some(site) = wanted.filter(|site| !site.is_empty()) {
        return Ok(site.to_owned());
    }
    let data = read(tools, RESOURCES, object([])).await?;
    let resources = match (&data, data.get("resources")) {
        (JsValue::Array(resources), _) | (_, Some(JsValue::Array(resources))) => resources.clone(),
        _ => Vec::new(),
    };
    let reads_jira =
        |scope: &JsValue| string(Some(scope)).is_some_and(|scope| scope.contains("jira"));
    let mut sites: Vec<String> = resources
        .iter()
        .filter_map(|resource| {
            let scopes = match resource.get("scopes") {
                Some(JsValue::Array(scopes)) => scopes,
                _ => return None,
            };
            let origin = site_origin(resource.get("url"))?;
            scopes.iter().any(reads_jira).then_some(origin)
        })
        .collect();
    sites.sort();
    sites.dedup();
    match (sites.pop(), sites.is_empty()) {
        (Some(site), true) => Ok(site),
        _ => Err(Rejected::SiteUnknown),
    }
}

/// Arguments of [`GET_ISSUE`] that ask only for some fields.
pub fn issue_request(cloud: &str, key: &str, fields: &[&str]) -> JsValue {
    object([
        ("cloudId", js(cloud)),
        ("issueIdOrKey", js(key)),
        (
            "fields",
            JsValue::Array(fields.iter().map(|field| js(*field)).collect()),
        ),
        ("responseContentFormat", js("markdown")),
    ])
}
