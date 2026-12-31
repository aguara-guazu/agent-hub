//! `modules/agents/desktop.ts`: tells the person, once each time, that the session of Claude Code of
//! the agents ended.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::{Host, Notice, Rounds, get};
use crate::i18n::Texts;
use crate::lock;

const EVERY: Duration = Duration::from_secs(15);

pub struct ClaudeSession(Arc<Rounds>);

impl ClaudeSession {
    pub fn new(host: Arc<dyn Host>, texts: Arc<Texts>) -> Self {
        let told = Arc::new(Mutex::new(None));
        Self(Arc::new(Rounds::new(EVERY, move || {
            let (host, texts, told) = (host.clone(), texts.clone(), told.clone());
            Box::pin(async move {
                if host.is_available() {
                    look(&*host, &texts, &told).await;
                }
            })
        })))
    }

    pub async fn poll(&self) {
        self.0.round().await;
    }

    pub fn start(&self) {
        self.0.start();
    }

    pub fn close(&self) {
        self.0.close();
    }
}

/// `None` when there is nothing to read or the core did not answer well.
async fn look(host: &dyn Host, texts: &Texts, told: &Mutex<Option<String>>) -> Option<()> {
    let answered = get(host, "/api/memory/teams/claude-session").await.ok()?;
    let session: Value = serde_json::from_str(&answered.body)
        .ok()
        .filter(|_| answered.ok())?;
    let episode = session.get("episode")?.as_str()?;
    if session.get("state")? == "ok" || episode.is_empty() || lock(told).as_deref() == Some(episode)
    {
        return None;
    }
    let mut seen = HashSet::new();
    let agents = session.get("agents")?.as_array()?.iter();
    let agents: Vec<&str> = agents
        .filter_map(|agent| agent.get("name")?.as_str())
        .filter(|name| seen.insert(*name))
        .collect();
    let agents = agents.join(", ");
    let stopped = |what: &str| session.get(what).and_then(Value::as_bool) == Some(true);
    let say = |key: &str| texts.text(&format!("claudeSession.{key}"), &[("agents", &agents)]);
    let (processing, assistant) = (stopped("processing"), stopped("assistant"));
    let others = match (agents.is_empty(), processing) {
        (false, true) => say("both"),
        (false, false) => say("body"),
        (true, true) => say("memory"),
        (true, false) => String::new(),
    };
    let body = match (assistant, others.is_empty()) {
        (false, _) => others,
        (true, false) => format!("{others} {}", say("alsoAssistant")),
        (true, true) => say("assistant"),
    };
    let notice = Notice {
        title: say("title"),
        body,
        route: "/home".to_owned(),
    };
    if host.show(notice) {
        *lock(told) = Some(episode.to_owned());
    }
    Some(())
}
