//! What is written in Jira and what is read right before. Nothing is written on a ticket that is
//! not assigned, at that moment, to the account the approved effect names.

use std::sync::{Arc, LazyLock};

use hub_contracts::memory::trimmed;
use hub_gateway::runtime::{CallResult, result_text};
use hub_js::{JsString, JsValue, iso_string, lower, parse, parse_date};
use hub_memory::Reply;
use hub_memory::data::{js, object, string, to_text};
use regress::Regex;
use url::Url;

use super::executor::{ActionContext, Adapter, Outcome};
use super::tools::{EffectTools, ToolFailure};

pub const USER_INFO: &str = "atlassianUserInfo";
pub const RESOURCES: &str = "getAccessibleAtlassianResources";
pub const GET_ISSUE: &str = "getJiraIssue";
const GET_TRANSITIONS: &str = "getTransitionsForJiraIssue";
const ADD_WORKLOG: &str = "addWorklogToJiraIssue";
const TRANSITION: &str = "transitionJiraIssue";
const ADD_COMMENT: &str = "addCommentToJiraIssue";

/// Worklogs are written in half hours.
const HOUR_STEP_SECONDS: f64 = 1800.0;
const MAX_TEXT: usize = 4000;
/// How deep a document of Atlassian is read.
const MAX_DEPTH: usize = 24;

#[allow(clippy::expect_used)]
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern")
}

pub static ISSUE_KEY: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Z][A-Z0-9_]*-\d+$"));
static REMOTE_ID: LazyLock<Regex> = LazyLock::new(|| regex(r"^\d{1,20}$"));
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

impl Rejected {
    pub fn code(self) -> &'static str {
        match self {
            Self::ToolOff => "tool_off",
            Self::ReadFailed => "read_failed",
            Self::ReadToolError => "read_tool_error",
            Self::ReadUnparsed => "read_unparsed",
            Self::SiteUnknown => "site_unknown",
        }
    }
}

impl From<Rejected> for String {
    fn from(rejected: Rejected) -> Self {
        rejected.code().to_owned()
    }
}

/// The JSON a result carries, when it is an object or a list.
fn payload(result: &CallResult) -> Option<JsValue> {
    let data = result.structured_content.clone();
    let data = data.or_else(|| parse(&result_text(result)).ok());
    data.filter(|data| matches!(data, JsValue::Object(_) | JsValue::Array(_)))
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
    payload(&result).ok_or(Rejected::ReadUnparsed)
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
        ("fields", field_list(fields)),
        ("responseContentFormat", js("markdown")),
    ])
}

fn field_list(fields: &[&str]) -> JsValue {
    JsValue::Array(fields.iter().map(|field| js(*field)).collect())
}

/// The state of a ticket, with no format of content: it carries no text.
fn status_request(cloud: &str, key: &str) -> JsValue {
    object([
        ("cloudId", js(cloud)),
        ("issueIdOrKey", js(key)),
        ("fields", field_list(&["status"])),
    ])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Worklog,
    Comment,
    Transition,
}

fn text(value: Option<&JsValue>) -> Option<&JsString> {
    match value {
        Some(JsValue::String(text)) => Some(text),
        _ => None,
    }
}

/// A text with something in it, of at most `max` units.
fn written(value: Option<&JsValue>, max: usize) -> bool {
    text(value).is_some_and(|text| {
        text.units().len() <= max && !trimmed(&text.to_string_lossy()).is_empty()
    })
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Worklog => "jira_worklog",
            Self::Comment => "jira_comment",
            Self::Transition => "jira_transition",
        }
    }

    fn accepts(self, effect: &JsValue) -> bool {
        let said = |name: &str| string(effect.get(name));
        let null = |name: &str| effect.get(name) == Some(&JsValue::Null);
        let common = said("kind").as_deref() == Some(self.name())
            && said("issue_key").is_some_and(|key| ISSUE_KEY.find(&key).is_some())
            && (null("site") || site_origin(effect.get("site")).is_some())
            && (null("account_id")
                || said("account_id").is_some_and(|id| ACCOUNT_ID.find(&id).is_some()));
        common
            && match self {
                Self::Worklog => {
                    let seconds = match effect.get("seconds") {
                        Some(JsValue::Number(seconds)) => *seconds,
                        _ => return false,
                    };
                    seconds.fract() == 0.0
                        && seconds >= HOUR_STEP_SECONDS
                        && seconds % HOUR_STEP_SECONDS == 0.0
                        && written(effect.get("started"), 64)
                        && said("started").and_then(|at| parse_date(&at)).is_some()
                        && written(effect.get("marker"), 300)
                        && written(effect.get("estimate_id"), 100)
                }
                Self::Transition => {
                    said("to_category").as_deref() == Some("done")
                        && (null("to_name") || said("to_name").is_some())
                        && written(effect.get("evidence_ref"), 200)
                }
                Self::Comment => {
                    written(effect.get("text"), MAX_TEXT)
                        && written(effect.get("evidence_ref"), 200)
                }
            }
    }
}

fn field(effect: &JsValue, name: &str) -> String {
    string(effect.get(name)).unwrap_or_default()
}

struct Guarded {
    cloud: String,
    issue: JsValue,
}

fn upper(value: Option<&JsValue>) -> String {
    let value = value.filter(|value| !matches!(value, JsValue::Null));
    value.map(to_text).unwrap_or_default().to_uppercase()
}

/// The account of the tools is the one the effect names and the ticket is assigned to it now. An
/// effect without an account, a ticket without assignee or any difference refuses.
async fn guard(
    tools: &dyn EffectTools,
    effect: &JsValue,
    fields: &[&str],
) -> Result<Guarded, String> {
    let pinned = string(effect.get("account_id")).filter(|account| !account.is_empty());
    let pinned = pinned.ok_or("account_unpinned")?;
    let cloud = resolve_site(tools, string(effect.get("site")).as_deref()).await?;
    let info = read(tools, USER_INFO, object([])).await?;
    let account = string(info.get("account_id"));
    let account = account
        .filter(|account| ACCOUNT_ID.find(account).is_some())
        .ok_or("identity_unverified")?;
    if account != pinned {
        return Err("account_mismatch".to_owned());
    }
    let key = field(effect, "issue_key");
    let mut wanted = vec!["assignee", "status"];
    wanted.extend_from_slice(fields);
    let issue = read(tools, GET_ISSUE, issue_request(&cloud, &key, &wanted)).await?;
    if upper(issue.get("key")) != key {
        return Err("issue_mismatch".to_owned());
    }
    let assignee = issue
        .get("fields")
        .and_then(|fields| fields.get("assignee"));
    let assignee = string(assignee.and_then(|assignee| assignee.get("accountId")));
    let assignee = assignee.ok_or("issue_unassigned")?;
    if assignee != account {
        return Err("assignee_mismatch".to_owned());
    }
    Ok(Guarded { cloud, issue })
}

fn is_done(issue: &JsValue) -> bool {
    let status = issue.get("fields").and_then(|fields| fields.get("status"));
    let category = status.and_then(|status| status.get("statusCategory"));
    string(category.and_then(|category| category.get("key"))).as_deref() == Some("done")
}

/// What is written in the body to know the own writing again when reconciling.
fn reference(context: &ActionContext) -> String {
    format!("ref {}", context.intent_id)
}

/// The id a writing answered with: only a numeric field counts as a receipt.
fn remote_id(result: &CallResult, keys: [&str; 2]) -> Option<String> {
    let data = payload(result)?;
    for source in [Some(&data), data.get("worklog"), data.get("comment")] {
        for key in keys {
            let candidate = match source.and_then(|source| source.get(key)) {
                Some(number @ JsValue::Number(_)) => to_text(number),
                Some(JsValue::String(text)) => text.to_string_lossy(),
                _ => continue,
            };
            if REMOTE_ID.find(&candidate).is_some() {
                return Some(candidate);
            }
            if matches!(
                source.and_then(|source| source.get(key)),
                Some(JsValue::Number(_))
            ) {
                return None;
            }
        }
    }
    None
}

/// The text of a body that may be markdown or a document of Atlassian.
fn plain(node: Option<&JsValue>, depth: usize) -> String {
    match node {
        Some(JsValue::String(text)) => text.to_string_lossy(),
        Some(node @ (JsValue::Object(_) | JsValue::Array(_))) if depth <= MAX_DEPTH => {
            let own = text(node.get("text")).map(JsString::to_string_lossy);
            let children = match node.get("content") {
                Some(JsValue::Array(children)) => children
                    .iter()
                    .map(|child| plain(Some(child), depth + 1))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            own.unwrap_or_default() + &children
        }
        _ => String::new(),
    }
}

enum Own {
    Found(String),
    Missing,
    /// Nothing can be said: entries are left to read.
    Unknown,
}

/// The entry of a history that carries the reference of the intent.
fn find_own(issue: &JsValue, kind: Kind, context: &ActionContext) -> Own {
    let (name, list, body) = match kind {
        Kind::Worklog => ("worklog", "worklogs", "comment"),
        _ => ("comment", "comments", "body"),
    };
    let container = issue.get("fields").and_then(|fields| fields.get(name));
    let Some(JsValue::Array(items)) = container.and_then(|container| container.get(list)) else {
        return Own::Unknown;
    };
    let reference = reference(context);
    let hit = items
        .iter()
        .find(|item| plain(item.get(body), 0).contains(&reference));
    if let Some(hit) = hit {
        return match hit.get("id") {
            Some(id @ (JsValue::String(_) | JsValue::Number(_))) => match to_text(id) {
                // 1.0.3 cannot tell this id from a history that says nothing.
                id if id == "unknown" => Own::Unknown,
                id => Own::Found(id),
            },
            _ => Own::Unknown,
        };
    }
    match container.and_then(|container| container.get("total")) {
        Some(JsValue::Number(total)) if items.len() as f64 >= *total => Own::Missing,
        _ => Own::Unknown,
    }
}

/// The guard and the history of an entry about to be written: the one already there, if any.
async fn check_entry(
    context: &ActionContext,
    kind: Kind,
    effect: &JsValue,
) -> Result<(Guarded, Option<String>), String> {
    let fields = match kind {
        Kind::Worklog => ["worklog"],
        _ => ["comment"],
    };
    let guarded = guard(context.tools.as_ref(), effect, &fields).await?;
    match find_own(&guarded.issue, kind, context) {
        Own::Unknown => Err("history_incomplete".to_owned()),
        Own::Found(id) => Ok((guarded, Some(id))),
        Own::Missing => Ok((guarded, None)),
    }
}

/// The only transition that leads to done; with a name, it must also be called so.
async fn select(tools: &dyn EffectTools, effect: &JsValue, cloud: &str) -> Result<String, String> {
    let request = object([
        ("cloudId", js(cloud)),
        ("issueIdOrKey", js(field(effect, "issue_key").as_str())),
    ]);
    let data = read(tools, GET_TRANSITIONS, request).await?;
    let all = match data.get("transitions") {
        Some(JsValue::Array(all)) => all.clone(),
        _ => Vec::new(),
    };
    let named = |value: &str| lower(trimmed(value)).into_owned();
    let wanted = string(effect.get("to_name")).map(|name| named(&name));
    let wanted = wanted.filter(|name| !name.is_empty());
    let mut matches = all.iter().filter_map(|item| {
        let to = item.get("to");
        let category = to.and_then(|to| to.get("statusCategory"));
        let done = string(category.and_then(|category| category.get("key")));
        let name = to.and_then(|to| to.get("name"));
        let name = name.filter(|name| !matches!(name, JsValue::Null));
        let name = named(&name.map(to_text).unwrap_or_default());
        let fits = item.get("isAvailable") != Some(&JsValue::Bool(false))
            && done.as_deref() == Some("done")
            && wanted.as_ref().is_none_or(|wanted| *wanted == name);
        let id = string(item.get("id")).filter(|id| REMOTE_ID.find(id).is_some());
        id.filter(|_| fits)
    });
    match (matches.next(), matches.next()) {
        (None, _) => Err("transition_unavailable".to_owned()),
        (Some(only), None) => Ok(only),
        _ => Err("transition_ambiguous".to_owned()),
    }
}

async fn check_transition(
    context: &ActionContext,
    effect: &JsValue,
) -> Result<(Guarded, String), String> {
    let tools = context.tools.as_ref();
    let guarded = guard(tools, effect, &[]).await?;
    if is_done(&guarded.issue) {
        return Err("already_done".to_owned());
    }
    let transition = select(tools, effect, &guarded.cloud).await?;
    Ok((guarded, transition))
}

/// Makes the writing and gives its result when it went through.
async fn send(
    context: &ActionContext,
    tool: &str,
    arguments: JsValue,
) -> Result<CallResult, Outcome> {
    match context.tools.call(tool, arguments).await {
        Err(ToolFailure::Denied) => Err(Outcome::rejected("tool_off")),
        Err(ToolFailure::Failed) => Err(Outcome::uncertain("send_threw")),
        Ok(result) if result.is_error => Err(Outcome::uncertain("tool_error")),
        Ok(result) => Ok(result),
    }
}

/// `2026-01-02T03:04:05.000+0000`, the form the worklog tool takes.
fn jira_instant(at: &str) -> String {
    let at = parse_date(at).and_then(iso_string);
    at.unwrap_or_default().replace('Z', "+0000")
}

async fn write_entry(context: &ActionContext, kind: Kind, effect: &JsValue) -> Outcome {
    let (guarded, existing) = match check_entry(context, kind, effect).await {
        Ok(checked) => checked,
        Err(code) => return Outcome::rejected(&code),
    };
    let key = field(effect, "issue_key");
    let (folder, keys) = match kind {
        Kind::Worklog => ("worklog", ["id", "worklogId"]),
        _ => ("comment", ["id", "commentId"]),
    };
    let done = |id: &str| Outcome::succeeded(format!("{key}/{folder}/{id}"));
    if let Some(id) = existing {
        return done(&id);
    }
    let mut arguments = vec![
        ("cloudId".into(), js(guarded.cloud.as_str())),
        ("issueIdOrKey".into(), js(key.as_str())),
    ];
    let reference = reference(context);
    let tool = match kind {
        Kind::Worklog => {
            let seconds = match effect.get("seconds") {
                Some(JsValue::Number(seconds)) => *seconds,
                _ => 0.0,
            };
            let spent = format!("{}m", to_text(&JsValue::Number(seconds / 60.0)));
            let body = format!("{} · {reference}", field(effect, "marker"));
            arguments.push(("timeSpent".into(), js(spent.as_str())));
            let started = jira_instant(&field(effect, "started"));
            arguments.push(("started".into(), js(started.as_str())));
            arguments.push(("commentBody".into(), js(body.as_str())));
            ADD_WORKLOG
        }
        _ => {
            let body = format!("{}\n\n_Agent Hub · {reference}_", field(effect, "text"));
            arguments.push(("commentBody".into(), js(body.as_str())));
            ADD_COMMENT
        }
    };
    arguments.push(("contentFormat".into(), js("markdown")));
    match send(context, tool, JsValue::Object(arguments)).await {
        Err(outcome) => outcome,
        Ok(result) => remote_id(&result, keys)
            .map_or_else(|| Outcome::uncertain("receipt_unparsed"), |id| done(&id)),
    }
}

async fn write_transition(context: &ActionContext, effect: &JsValue) -> Outcome {
    let (guarded, transition) = match check_transition(context, effect).await {
        Ok(checked) => checked,
        Err(code) => return Outcome::rejected(&code),
    };
    let key = field(effect, "issue_key");
    let id = object([("id", js(transition.as_str()))]);
    let arguments = object([
        ("cloudId", js(guarded.cloud.as_str())),
        ("issueIdOrKey", js(key.as_str())),
        ("transition", id),
    ]);
    if let Err(outcome) = send(context, TRANSITION, arguments).await {
        return outcome;
    }
    // The answer of the writing is not read: the receipt is the state of the ticket read again.
    let request = status_request(&guarded.cloud, &key);
    match read(context.tools.as_ref(), GET_ISSUE, request).await {
        Ok(after) if is_done(&after) => {
            Outcome::succeeded(format!("{key}/transition/{transition}"))
        }
        _ => Outcome::uncertain("not_confirmed"),
    }
}

/// The catalog server of each Jira site.
pub type ServerOf = Arc<dyn Fn(Option<&str>) -> Option<String> + Send + Sync>;

/// One of the three writings in Jira.
pub struct JiraAdapter {
    kind: Kind,
    /// Without it, the intent goes on only when one server publishes the tools.
    server: Option<ServerOf>,
}

/// The three adapters of Jira, for the closed list of the executor.
pub fn adapters(server: Option<ServerOf>) -> Vec<Arc<dyn Adapter>> {
    let kinds = [Kind::Worklog, Kind::Transition, Kind::Comment];
    kinds
        .into_iter()
        .map(|kind| {
            let server = server.clone();
            Arc::new(JiraAdapter { kind, server }) as Arc<dyn Adapter>
        })
        .collect()
}

impl Adapter for JiraAdapter {
    fn kind(&self) -> &'static str {
        self.kind.name()
    }

    fn tools(&self) -> &'static [&'static str] {
        match self.kind {
            Kind::Worklog => &[USER_INFO, RESOURCES, GET_ISSUE, ADD_WORKLOG],
            Kind::Comment => &[USER_INFO, RESOURCES, GET_ISSUE, ADD_COMMENT],
            Kind::Transition => &[USER_INFO, RESOURCES, GET_ISSUE, GET_TRANSITIONS, TRANSITION],
        }
    }

    fn server(&self, effect: &JsValue) -> Option<String> {
        let server = self.server.as_ref()?;
        server(string(effect.get("site")).as_deref())
    }

    fn accepts(&self, effect: &JsValue) -> bool {
        self.kind.accepts(effect)
    }

    fn prepare<'a>(
        &'a self,
        context: &'a ActionContext,
        effect: &'a JsValue,
    ) -> Reply<'a, JsValue, String> {
        Box::pin(async move {
            match self.kind {
                Kind::Transition => drop(check_transition(context, effect).await?),
                kind => drop(check_entry(context, kind, effect).await?),
            }
            Ok(effect.clone())
        })
    }

    fn execute<'a>(
        &'a self,
        context: &'a ActionContext,
        prepared: &'a JsValue,
    ) -> Reply<'a, Outcome, String> {
        Box::pin(async move {
            Ok(match self.kind {
                Kind::Transition => write_transition(context, prepared).await,
                kind => write_entry(context, kind, prepared).await,
            })
        })
    }

    fn reconcile<'a>(
        &'a self,
        context: &'a ActionContext,
        effect: &'a JsValue,
    ) -> Reply<'a, Option<Outcome>, String> {
        Box::pin(async move {
            let tools = context.tools.as_ref();
            let wanted = string(effect.get("site"));
            let Ok(cloud) = resolve_site(tools, wanted.as_deref()).await else {
                return Ok(None);
            };
            let key = field(effect, "issue_key");
            let fields = match self.kind {
                Kind::Worklog => "worklog",
                Kind::Comment => "comment",
                Kind::Transition => "status",
            };
            let request = match self.kind {
                Kind::Transition => status_request(&cloud, &key),
                _ => issue_request(&cloud, &key, &[fields]),
            };
            let issue = read(tools, GET_ISSUE, request).await?;
            // A ticket already done is evidence of the result, not of who moved it.
            if self.kind == Kind::Transition {
                let done = is_done(&issue);
                return Ok(done.then(|| Outcome::succeeded(format!("{key}/status/done"))));
            }
            Ok(match find_own(&issue, self.kind, context) {
                Own::Found(id) => Some(Outcome::succeeded(format!("{key}/{fields}/{id}"))),
                _ => None,
            })
        })
    }
}
