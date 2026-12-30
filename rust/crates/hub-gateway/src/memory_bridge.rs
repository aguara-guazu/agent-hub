//! The bridge between the gateway and the local memory (`memory-bridge.ts`): which upstream is
//! the memory, which operations are known to read, and what a Jira result says about its issues.

use hub_js::JsValue;
use url::Url;

use crate::js::{get_str, object, string, truthy};
use crate::runtime::CallResult;

pub const MEMORY_META_KEY: &str = "agenthub/agent";
const MEMORY_PATH: &str = "/api/memory/mcp";
const LOOPBACK: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];
/// Jira tools that change an issue (Atlassian MCP and mcp-atlassian).
const JIRA_WRITES: [&str; 10] = [
    "createjiraissue",
    "editjiraissue",
    "transitionjiraissue",
    "addcommenttojiraissue",
    "addworklogtojiraissue",
    "jira_create_issue",
    "jira_update_issue",
    "jira_transition_issue",
    "jira_add_comment",
    "jira_add_worklog",
];
/// Reads of one issue, used to fetch its state after a write.
pub const JIRA_REREADS: [&str; 2] = ["getjiraissue", "jira_get_issue"];
const REREAD_FIELDS: [&str; 8] = [
    "summary",
    "description",
    "status",
    "issuetype",
    "priority",
    "assignee",
    "updated",
    "project",
];
const MEMORY_READS: [&str; 7] = [
    "context",
    "search",
    "get_entity",
    "get_task",
    "list_tasks",
    "task_stats",
    "skill_reference",
];
const ATLASSIAN_READS: [&str; 5] = [
    "getAccessibleAtlassianResources",
    "atlassianUserInfo",
    "getJiraIssue",
    "searchJiraIssuesUsingJql",
    "getVisibleJiraProjects",
];

/// Whether the address is the memory server of the local core.
pub fn is_memory_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| LOOPBACK.contains(&host))
            && url.path().trim_end_matches('/') == MEMORY_PATH
    })
}

/// Annotations of an operation that is only known to read at its actual endpoint; the name of a
/// server or a similar tool name is not enough.
pub fn resident_read_annotations(
    transport: &str,
    url: &str,
    tool_name: &str,
    hub_url: Option<&str>,
) -> Option<JsValue> {
    if transport != "http" {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    let filled = |part: Option<&str>| part.is_some_and(|part| !part.is_empty());
    if !parsed.username().is_empty()
        || filled(parsed.password())
        || filled(parsed.query())
        || filled(parsed.fragment())
    {
        return None;
    }
    if let Some(hub) = hub_url.filter(|hub| !hub.is_empty())
        && MEMORY_READS.contains(&tool_name)
        && is_memory_url(url)
        && parsed.origin() == Url::parse(hub).ok()?.origin()
    {
        return Some(object([("readOnlyHint", JsValue::Bool(true))]));
    }
    let path = parsed.path();
    let path = path.strip_suffix('/').unwrap_or(path);
    (ATLASSIAN_READS.contains(&tool_name)
        && parsed.origin().ascii_serialization() == "https://mcp.atlassian.com"
        && matches!(path, "/v1/sse" | "/v1/mcp" | "/v1/mcp/authv2"))
    .then(|| {
        object([
            ("readOnlyHint", JsValue::Bool(true)),
            ("openWorldHint", JsValue::Bool(true)),
        ])
    })
}

pub fn is_jira_tool(tool_name: &str) -> bool {
    tool_name.to_ascii_lowercase().contains("jira")
}

pub fn is_jira_write(tool_name: &str) -> bool {
    JIRA_WRITES.contains(&hub_js::lower(tool_name).as_ref())
}

/// `^[A-Z][A-Z0-9_]{0,19}-\d{1,9}$`
fn is_issue_key(key: &str) -> bool {
    let Some((project, number)) = key.split_once('-') else {
        return false;
    };
    project.len() <= 20
        && project.starts_with(|first: char| first.is_ascii_uppercase())
        && project
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        && (1..=9).contains(&number.len())
        && number.bytes().all(|byte| byte.is_ascii_digit())
}

/// The structured content and every text block that is JSON.
fn parsed_content(result: &CallResult) -> Vec<JsValue> {
    let structured = result
        .structured_content
        .iter()
        .filter(|value| truthy(Some(value)))
        .cloned();
    let texts = result.content.iter().filter_map(|item| {
        if get_str(item, "type")? != "text" {
            return None;
        }
        hub_js::parse(&get_str(item, "text")?).ok()
    });
    structured.chain(texts).collect()
}

/// Issues shaped as the Jira REST API returns them (`key` and `fields`) near the top of a result.
pub fn issues_in(result: &CallResult) -> Vec<JsValue> {
    fn visit(value: &JsValue, depth: usize, found: &mut Vec<(String, JsValue)>) {
        if depth > 4 {
            return;
        }
        match value {
            JsValue::Array(items) => {
                for item in items {
                    visit(item, depth + 1, found);
                }
            }
            JsValue::Object(entries) => {
                let fields = match value.get("fields") {
                    Some(fields @ (JsValue::Object(_) | JsValue::Array(_))) => fields,
                    _ => value,
                };
                let key = get_str(value, "key").filter(|key| is_issue_key(key));
                if let Some(key) = key
                    && truthy(fields.get("status"))
                    && truthy(fields.get("summary"))
                {
                    match found.iter_mut().find(|(known, _)| *known == key) {
                        Some(entry) => entry.1 = value.clone(),
                        None => found.push((key, value.clone())),
                    }
                    return;
                }
                for (_, nested) in entries {
                    visit(nested, depth + 1, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    for value in parsed_content(result) {
        visit(&value, 0, &mut found);
    }
    found.into_iter().map(|(_, issue)| issue).collect()
}

/// `String.prototype.trim`.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// The key of the issue a write touched: the argument, or the one a creation returns.
pub fn written_key(args: &JsValue, result: &CallResult) -> Option<String> {
    let raw = match args.get("issueIdOrKey") {
        None | Some(JsValue::Null) => args.get("issue_key"),
        found => found,
    };
    let from_args = raw
        .and_then(JsValue::as_str_units)
        .map(|raw| hub_js::upper(js_trim(&raw.to_string_lossy())).into_owned())
        .unwrap_or_default();
    let numeric = !from_args.is_empty() && from_args.bytes().all(|byte| byte.is_ascii_digit());
    if is_issue_key(&from_args) || numeric {
        return Some(from_args);
    }
    parsed_content(result)
        .iter()
        .filter_map(|value| get_str(value, "key"))
        .find(|key| is_issue_key(key))
}

/// Arguments of the read: Atlassian asks for `cloudId`, mcp-atlassian for `issue_key`.
pub fn reread_args(tool_name: &str, args: &JsValue, key: &str) -> Option<JsValue> {
    if hub_js::lower(tool_name) == "jira_get_issue" {
        return Some(object([
            ("issue_key", string(key)),
            ("fields", string(&REREAD_FIELDS.join(","))),
        ]));
    }
    let cloud = get_str(args, "cloudId")?;
    Some(object([
        ("cloudId", string(&cloud)),
        ("issueIdOrKey", string(key)),
        (
            "fields",
            JsValue::Array(REREAD_FIELDS.iter().map(|field| string(field)).collect()),
        ),
    ]))
}

fn site_of(cloud_id: &str) -> Option<String> {
    let cloud = js_trim(cloud_id);
    let host = cloud.strip_prefix("https://").unwrap_or(cloud);
    let host = match host.split_once('/') {
        Some((_, path)) if path.contains(['\n', '\r', '\u{2028}', '\u{2029}']) => return None,
        Some((host, _)) => host,
        None => host,
    };
    let host = host.to_ascii_lowercase();
    let site = host.strip_suffix(".atlassian.net")?;
    (!site.is_empty()
        && site
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
    .then(|| format!("https://{host}"))
}

/// A `cloudId` that is the host of the site allows linking to the issue.
pub fn site_from_args(args: &JsValue) -> Option<String> {
    site_of(&get_str(args, "cloudId")?)
}

/// Rovo also accepts a cloud UUID; it is resolved without guessing a tenant.
pub fn site_from_resources(result: &CallResult, cloud_id: &str) -> Option<String> {
    fn visit(value: &JsValue, cloud_id: &str, depth: usize) -> Option<String> {
        if depth > 5 {
            return None;
        }
        let nested: Vec<&JsValue> = match value {
            JsValue::Array(items) => items.iter().collect(),
            JsValue::Object(entries) => {
                if get_str(value, "id").as_deref() == Some(cloud_id)
                    && let Some(url) = get_str(value, "url")
                {
                    return site_of(&url);
                }
                entries.iter().map(|(_, nested)| nested).collect()
            }
            _ => return None,
        };
        nested
            .into_iter()
            .find_map(|nested| visit(nested, cloud_id, depth + 1))
    }
    parsed_content(result)
        .iter()
        .find_map(|value| visit(value, cloud_id, 0))
}
