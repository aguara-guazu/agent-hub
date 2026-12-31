//! Who the person is in Jira and whom a ticket is assigned to, to propose writing on it.

use std::sync::Arc;

use hub_gateway::runtime::CallTrace;
use hub_js::JsValue;
use hub_memory::data::{object, string, to_text};
use hub_memory::schedules::daily::JiraGuard;
use hub_memory::{Error, Reply};

use super::jira::{self, ACCOUNT_ID, ISSUE_KEY};
use super::tools::{EffectTools, ServerTools};
use crate::jira_server;
use crate::upstream::Upstream;

/// The tools of the server of Jira in use, or `None` without one.
type Resolve = Box<dyn Fn() -> Option<Arc<dyn EffectTools>> + Send + Sync>;

/// Nothing is kept between calls, and whatever cannot be told is left unverified: what writes
/// checks again right before it does.
pub struct Guard {
    resolve: Resolve,
}

impl Guard {
    pub fn new(upstream: Arc<Upstream>) -> Self {
        Self::over(Box::new(move || {
            let owner = upstream.owner();
            let server = upstream
                .switches()
                .work(|sql| jira_server::current(sql, owner));
            let server = server.ok().flatten()?;
            let tools = ServerTools::new(upstream.clone(), server, CallTrace::default());
            Some(Arc::new(tools))
        }))
    }

    pub fn over(resolve: Resolve) -> Self {
        Self { resolve }
    }
}

fn account(value: Option<&JsValue>) -> Option<String> {
    string(value).filter(|account| ACCOUNT_ID.find(account).is_some())
}

async fn assignee(tools: &dyn EffectTools, key: &str) -> Option<(Option<String>, bool)> {
    let cloud = jira::resolve_site(tools, None).await.ok()?;
    let request = jira::issue_request(&cloud, key, &["assignee"]);
    let issue = jira::read(tools, jira::GET_ISSUE, request).await.ok()?;
    let answered = issue.get("key").filter(|key| !matches!(key, JsValue::Null));
    let answered = answered.map(to_text).unwrap_or_default();
    if answered.to_uppercase() != key {
        return None;
    }
    match issue.get("fields")?.get("assignee")? {
        JsValue::Null => Some((None, true)),
        assignee => account(assignee.get("accountId")).map(|account| (Some(account), true)),
    }
}

impl JiraGuard for Guard {
    fn owner_account_id(&self) -> Reply<'_, Option<String>, Error> {
        Box::pin(async {
            let Some(tools) = (self.resolve)() else {
                return Ok(None);
            };
            let info = jira::read(tools.as_ref(), jira::USER_INFO, object([])).await;
            Ok(info.ok().and_then(|info| account(info.get("account_id"))))
        })
    }

    fn assignee_of<'a>(&'a self, issue_key: &'a str) -> Reply<'a, (Option<String>, bool), Error> {
        Box::pin(async move {
            let unverified = (None, false);
            let tools = (self.resolve)().filter(|_| ISSUE_KEY.find(issue_key).is_some());
            let Some(tools) = tools else {
                return Ok(unverified);
            };
            Ok(assignee(tools.as_ref(), issue_key)
                .await
                .unwrap_or(unverified))
        })
    }
}
