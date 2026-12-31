//! `schedule-feed.ts`: what the clock of the core did, and how it is told.

use serde::Deserialize;

use super::super::Notice;
use crate::i18n::Texts;

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Event {
    pub seq: i64,
    #[serde(rename = "type")]
    pub kind: String,
    /// `agent`, `human` or `system`.
    pub actor_kind: String,
    #[serde(default)]
    pub schedule_id: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// Of `run.persisted`.
    #[serde(default)]
    pub artifact_kind: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ActiveRun {
    pub run_id: String,
    #[serde(default)]
    pub deadline_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Feed {
    pub events: Vec<Event>,
    /// The last event that the core has. Without `after`, where to begin.
    pub cursor: i64,
    #[serde(default)]
    pub active_runs: Option<Vec<ActiveRun>>,
}

/// Where the reading goes.
#[derive(Debug, Default)]
pub struct Cursor(Option<i64>);

impl Cursor {
    pub fn path(&self) -> String {
        let after = self
            .0
            .map_or_else(String::new, |seq| format!("?after={seq}"));
        format!("/api/memory/schedules/feed{after}")
    }

    /// Gives the new events and moves on. The first reading only tells where to begin.
    pub fn take(&mut self, feed: Feed) -> (Vec<Event>, Vec<ActiveRun>) {
        let known = self.0;
        let seen = feed.events.iter().map(|event| event.seq);
        self.0 = seen.chain([known.unwrap_or(0), feed.cursor]).max();
        let fresh = feed.events.into_iter();
        let fresh = fresh.filter(|event| known.is_some_and(|known| event.seq > known));
        (fresh.collect(), feed.active_runs.unwrap_or_default())
    }
}

/// A brief or a close that is ready. `None` for any other event.
pub fn delivery(event: &Event, texts: &Texts) -> Option<Notice> {
    let run = event.run_id.as_ref().filter(|run| !run.is_empty())?;
    let ready = match event.artifact_kind.as_deref() {
        _ if event.kind != "run.persisted" => return None,
        Some("close") => "schedules.closeReady",
        Some("brief") => "schedules.briefReady",
        _ => return None,
    };
    let title = event.title.clone();
    Some(Notice {
        title: texts.text(ready, &[]),
        body: title.unwrap_or_else(|| texts.text("schedules.openDelivery", &[])),
        route: format!("/deliveries/{run}"),
    })
}

/// What an agent did to a schedule. What the person or the system do is not told.
pub fn change(event: &Event) -> Option<&'static str> {
    match event.kind.as_str() {
        _ if event.actor_kind != "agent" => None,
        "schedule.created" => Some("created"),
        "schedule.updated" => Some("updated"),
        "schedule.cancelled" => Some("cancelled"),
        _ => None,
    }
}

/// One notice for what changed together.
pub fn changes(events: &[Event], texts: &Texts) -> Option<Notice> {
    let kinds: Vec<&str> = events.iter().filter_map(change).collect();
    let (first, kind) = (events.first()?, *kinds.first()?);
    if events.len() == 1 {
        let name = first.title.clone();
        let name = name.unwrap_or_else(|| texts.text("schedules.unnamed", &[]));
        let id = first.schedule_id.as_ref().filter(|id| !id.is_empty());
        return Some(Notice {
            title: texts.text(&format!("schedules.{kind}"), &[("name", &name)]),
            body: texts.text(&format!("schedules.{kind}Body"), &[]),
            route: id.map_or_else(
                || "/schedules".to_owned(),
                |id| format!("/schedules?focus={id}"),
            ),
        });
    }
    let together = kinds.iter().all(|other| *other == kind);
    let key = match kind {
        "created" if together => "schedules.batchCreated",
        "cancelled" if together => "schedules.batchCancelled",
        _ => "schedules.batchUpdated",
    };
    Some(Notice {
        title: texts.many(key, events.len(), &[]),
        body: texts.text("schedules.batchBody", &[]),
        route: "/schedules".to_owned(),
    })
}
