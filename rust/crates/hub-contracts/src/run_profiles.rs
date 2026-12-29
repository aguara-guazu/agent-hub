//! `packages/shared/src/run-profiles.ts`: the fixed capability of the scheduler's run identities.
//! A profile is applied after the owner's and client's rules, and denies whatever it does not list.

use crate::core::text_enum;

text_enum!(
    /// `HubRunAction` reads memory and reports through the run channel; `HubEffects` is the executor's identity
    /// and is never handed to a model or an external process.
    RunProfileKind { HubRunAction = "hub_run_action", HubEffects = "hub_effects" }
);

pub const RUN_PROFILE_VERSION: u32 = 1;
pub const RUN_PROFILE_DENIAL: &str = "Tool outside the fixed capability of this run profile";

const ACTION_MEMORY_TOOLS: [&str; 14] = [
    "context",
    "search",
    "get_entity",
    "list_entities",
    "timeline",
    "get_evidence",
    "list_records",
    "list_tasks",
    "get_task",
    "task_stats",
    "list_notes",
    "transcript",
    "health",
    "run_report",
];
const ATLASSIAN_TOOLS: [&str; 13] = [
    "atlassianuserinfo",
    "getaccessibleatlassianresources",
    "getjiraissue",
    "searchjiraissuesusingjql",
    "gettransitionsforjiraissue",
    "addworklogtojiraissue",
    "transitionjiraissue",
    "addcommenttojiraissue",
    "jira_get_issue",
    "jira_get_transitions",
    "jira_add_worklog",
    "jira_transition_issue",
    "jira_add_comment",
];
const SLACK_TOOLS: [&str; 6] = [
    "slack_send_message",
    "slack_read_user_profile",
    "slack_read_channel",
    "slack_read_thread",
    "slack_search_users",
    "auth_test",
];

pub fn is_run_profile(cli_kind: &str) -> bool {
    RunProfileKind::parse(cli_kind).is_some()
}

#[derive(Clone, Copy, Debug)]
pub struct ProfileEndpoint<'a> {
    pub transport: &'a str,
    pub url: &'a str,
}

#[derive(Clone, Copy, Debug)]
pub struct ProfileToolRef<'a> {
    /// The server is the hub's built-in memory.
    pub memory: bool,
    /// Name the server publishes, without the exposed prefix.
    pub tool: &'a str,
    /// `HubEffects` requires it: the bound depends on whose server it is, not only on the tool name.
    pub endpoint: Option<ProfileEndpoint<'a>>,
}

fn https_host(endpoint: Option<ProfileEndpoint<'_>>) -> Option<String> {
    let endpoint = endpoint.filter(|endpoint| endpoint.transport == "http")?;
    let url = url::Url::parse(endpoint.url)
        .ok()
        .filter(|url| url.scheme() == "https")?;
    url.host_str().map(|host| host.to_ascii_lowercase())
}

fn in_domain(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

pub fn profile_allows_tool(kind: RunProfileKind, reference: ProfileToolRef<'_>) -> bool {
    if kind == RunProfileKind::HubRunAction {
        return reference.memory && ACTION_MEMORY_TOOLS.contains(&reference.tool);
    }
    if reference.memory {
        return false;
    }
    let Some(host) = https_host(reference.endpoint) else {
        return false;
    };
    let name = hub_js::lower(reference.tool);
    let name = name.as_ref();
    let atlassian = ATLASSIAN_TOOLS.contains(&name);
    (atlassian && (in_domain(&host, "atlassian.com") || in_domain(&host, "atlassian.net")))
        || (SLACK_TOOLS.contains(&name) && in_domain(&host, "slack.com"))
}
