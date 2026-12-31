//! What the assistants read and write outside their own tables, as the running service gives it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hub_js::JsValue;
use hub_store::Secret;
use serde_json::Value;
use url::Url;

use super::attention::{Desk, Exclude};
use super::context::retrieve;
use super::jira::{AssistantJira, LiveEvidence, LiveIssue};
use super::notifications::Enabled;
use super::notion::ContractTracker;
use super::portfolio::{Identities, SlackAccount};
use super::runtime::{Mirror, Wake};
use super::settings::settings;
use super::slack::{Channel, Slack, Watched};
use crate::ai::QueryVectors;
use crate::cancel::Cancel;
use crate::connectors::http::{Web, WebRequest};
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::projects::tasks::jira::mirror;
use crate::schedules::daily::JiraGuard;
use crate::sql::write;
use crate::store::Store;

const MIRROR_ACTOR: &str = "assistant:jira-sync";
const KNOWN_MS: i64 = 300_000;
const UNKNOWN_MS: i64 = 60_000;
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(8);
const ACCOUNT_LIMIT: usize = 180;

/// What the attention and the work of a project read through the running service.
pub struct AssistantDesk {
    pub store: Store,
    pub queries: Arc<QueryVectors>,
    pub slack: Arc<Slack>,
    pub jira: Arc<AssistantJira>,
    pub contracts: Arc<ContractTracker>,
    /// Whether a module takes work now: false for all of them once the assistants close.
    pub enabled: Enabled,
}

impl Desk for AssistantDesk {
    fn lookup<'a>(
        &'a self,
        project: &'a str,
        query: &'a str,
        exclude: Exclude,
    ) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(retrieve(
            &self.store,
            &self.queries,
            project,
            query,
            exclude,
        ))
    }

    fn channel<'a>(
        &'a self,
        project: &'a str,
        watch: &'a Value,
        cancel: &'a Cancel,
    ) -> Reply<'a, Box<dyn Channel>, Error> {
        Box::pin(async move {
            let enabled = self.enabled.clone();
            let gate = Arc::new(move || {
                ["assistants", "memory", "connections"]
                    .into_iter()
                    .all(|module| enabled(module))
            });
            let watched = Watched::new(watch);
            let access = self.slack.access(project, watched, gate, cancel.clone());
            Ok(Box::new(access.await?) as Box<dyn Channel>)
        })
    }

    fn current<'a>(&'a self, project: &'a str, version: f64) -> Reply<'a, bool, Error> {
        Box::pin(async move {
            let id = project.to_owned();
            let found = write(&self.store.context.db, move |sql| settings(sql, &id)).await?;
            Ok((self.enabled)("assistants")
                && (self.enabled)("memory")
                && found.config["active"] == true
                && found.version == version)
        })
    }

    fn live_evidence<'a>(
        &'a self,
        project: &'a str,
        case: &'a JsValue,
        question: &'a str,
        cancel: &'a Cancel,
    ) -> Reply<'a, LiveEvidence, Error> {
        let row = Some(case).filter(|case| !matches!(case, JsValue::Null));
        Box::pin(self.jira.evidence(project, row, question, cancel))
    }

    fn jira_enabled(&self) -> bool {
        (self.enabled)("connections") && (self.enabled)("mcp")
    }

    fn contract_evidence<'a>(&'a self, project: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(self.contracts.evidence(project))
    }

    fn contracts_enabled(&self) -> bool {
        self.contracts.enabled()
    }

    fn activities<'a>(&'a self, project: &'a str) -> Reply<'a, Vec<JsValue>, Error> {
        Box::pin(self.contracts.activities(project))
    }
}

/// Writes what Jira answered into the tasks of a project.
pub struct TaskMirror {
    pub store: Store,
}

impl Mirror for TaskMirror {
    fn jira<'a>(&'a self, project: &'a str, issues: &'a [LiveIssue]) -> Reply<'a, (), Error> {
        Box::pin(async move {
            let project = project.to_owned();
            let issues: Vec<_> = issues.iter().map(|live| live.issue.clone()).collect();
            write(&self.store.context.db, move |sql| {
                mirror(sql, issues, MIRROR_ACTOR, Some(&project))
            })
            .await?;
            Ok(())
        })
    }
}

/// The accounts of the connections. A name or a site account is asked once and remembered.
pub struct Accounts {
    store: Store,
    slack: Arc<Slack>,
    web: Arc<dyn Web>,
    jira: Option<Arc<dyn JiraGuard>>,
    enabled: Enabled,
    /// Until when each answer holds.
    known: Mutex<HashMap<String, (i64, Option<String>)>>,
}

impl Accounts {
    pub fn new(
        store: Store,
        slack: Arc<Slack>,
        web: Arc<dyn Web>,
        jira: Option<Arc<dyn JiraGuard>>,
        enabled: Enabled,
    ) -> Self {
        Self {
            store,
            slack,
            web,
            jira,
            enabled,
            known: Mutex::default(),
        }
    }

    fn remembered(&self, key: &str) -> Option<Option<String>> {
        let now = self.store.context.clock.now_ms();
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = known.get(key).filter(|(until, _)| *until > now);
        entry.map(|(_, value)| value.clone())
    }

    fn remember(&self, key: String, value: Option<String>) -> Option<String> {
        let kept = match value.as_deref() {
            Some(text) if !text.is_empty() => KNOWN_MS,
            _ => UNKNOWN_MS,
        };
        let until = self.store.context.clock.now_ms() + kept;
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        known.insert(key, (until, value.clone()));
        value
    }

    /// The account of the person in the site of a Jira connection.
    async fn site_account(&self, connector: &str, site: &str) -> Result<Option<String>> {
        let Some(stored) = self.store.context.vault.read(connector)? else {
            return Ok(None);
        };
        let credential = |key: &str| {
            let value = crate::data::string(stored.expose().get(key));
            value.filter(|value| !value.is_empty())
        };
        let Ok(url) = Url::parse(site) else {
            return Ok(None);
        };
        let atlassian = url
            .host_str()
            .is_some_and(|host| host.ends_with(".atlassian.net"));
        let plain = url.username().is_empty() && url.password().is_none_or(str::is_empty);
        let (Some(email), Some(token)) = (credential("email"), credential("token")) else {
            return Ok(None);
        };
        if url.scheme() != "https" || !atlassian || !plain {
            return Ok(None);
        }
        let basic = Secret::new(format!("{email}:{token}"));
        let request = WebRequest {
            method: "GET",
            url: format!("{}/rest/api/3/myself", url.origin().ascii_serialization()),
            headers: vec![(
                "Authorization",
                format!("Basic {}", STANDARD.encode(basic.expose())),
            )],
            body: None,
            timeout: ACCOUNT_TIMEOUT,
        };
        let Ok(answer) = self.web.send(request).await else {
            return Ok(None);
        };
        if !answer.ok() {
            return Ok(None);
        }
        let body: Value = serde_json::from_slice(&answer.body).unwrap_or_default();
        Ok(body["accountId"]
            .as_str()
            .filter(|id| id.encode_utf16().count() <= ACCOUNT_LIMIT)
            .map(str::to_owned))
    }
}

impl Identities for Accounts {
    fn slack<'a>(&'a self, connector: &'a str) -> Reply<'a, Option<SlackAccount>, Error> {
        Box::pin(self.slack.identity(connector))
    }

    fn jira(&self) -> Reply<'_, Option<String>, Error> {
        Box::pin(async move {
            let Some(guard) = self.jira.as_ref().filter(|_| (self.enabled)("mcp")) else {
                return Ok(None);
            };
            if let Some(value) = self.remembered("") {
                return Ok(value);
            }
            let value = guard.owner_account_id().await?;
            Ok(self.remember(String::new(), value))
        })
    }

    fn channel_name<'a>(
        &'a self,
        connector: &'a str,
        channel: &'a str,
    ) -> Reply<'a, Option<String>, Error> {
        Box::pin(async move {
            let key = format!("{connector}/{channel}");
            if let Some(value) = self.remembered(&key) {
                return Ok(value);
            }
            let name = self
                .slack
                .channel_name(connector, channel, &Cancel::never())
                .await;
            Ok(self.remember(key, name.unwrap_or_default()))
        })
    }

    fn jira_for<'a>(
        &'a self,
        connector: &'a str,
        site: &'a str,
    ) -> Reply<'a, Option<String>, Error> {
        Box::pin(async move {
            let key = format!("{connector}/{site}");
            if let Some(value) = self.remembered(&key) {
                return Ok(value);
            }
            let account = self.site_account(connector, site).await;
            Ok(self.remember(key, account.unwrap_or_default()))
        })
    }
}

/// Holds macOS awake with a `caffeinate` bound to this process; nothing on other systems.
pub struct Caffeinate {
    program: Option<PathBuf>,
    child: Mutex<Option<Child>>,
}

impl Caffeinate {
    pub fn system() -> Self {
        Self {
            program: cfg!(target_os = "macos").then(|| PathBuf::from("/usr/bin/caffeinate")),
            child: Mutex::default(),
        }
    }
}

impl Wake for Caffeinate {
    fn keep(&self, awake: bool) {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        if child
            .as_mut()
            .is_some_and(|running| !matches!(running.try_wait(), Ok(None)))
        {
            *child = None;
        }
        if !awake {
            if let Some(mut running) = child.take() {
                // Both fail only once the process is gone.
                let _ = running.kill();
                let _ = running.wait();
            }
        } else if let (None, Some(program)) = (child.as_ref(), &self.program) {
            let started = Command::new(program)
                .args(["-i", "-w", &std::process::id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            *child = started.ok();
        }
    }
}
