//! The close of the day of one project, rendered with the synthesis and delivery in force and with
//! proposed ones. Nothing is written or sent.

use std::sync::Arc;

use hub_js::{JsValue, iso_string};
use serde_json::Value;

use super::slack::digest;
use crate::cancel::Cancel;
use crate::data::{js, object};
use crate::error::Result;
use crate::module::Reply;
use crate::schedules::admin::Zone;
use crate::schedules::contract::{AttentionLine, RunContext};
use crate::schedules::daily::JiraGuard;
use crate::schedules::daily::close::{Automation, DailyClose, render};
use crate::store::Store;

/// What the close reads of the rest of the Hub.
#[derive(Clone)]
pub struct CloseSources {
    pub store: Store,
    pub zone: Zone,
    pub automation: Option<Arc<dyn Automation>>,
    pub jira: Option<Arc<dyn JiraGuard>>,
}

/// The two sides to compare, already validated.
#[derive(Clone, Debug, Default)]
pub struct Comparison {
    pub current: Option<Value>,
    pub proposed: Option<Value>,
    /// Where the proposed close would be delivered; the schedule in force when absent.
    pub delivery: Option<Vec<String>>,
}

/// The automation as seen by one project.
struct Only {
    activated: Vec<AttentionLine>,
    project: String,
    source: Option<Arc<dyn Automation>>,
}

impl Automation for Only {
    fn activated(&self) -> Reply<'_, Vec<AttentionLine>, crate::Error> {
        let activated = self.activated.clone();
        Box::pin(async { Ok(activated) })
    }

    fn pushes(&self) -> Reply<'_, Vec<AttentionLine>, crate::Error> {
        Box::pin(async move {
            let mut pushes = match &self.source {
                Some(source) => source.pushes().await?,
                None => Vec::new(),
            };
            pushes.retain(|push| push.project_id.as_deref() == Some(self.project.as_str()));
            Ok(pushes)
        })
    }
}

async fn delivery_in_force(store: &Store) -> Result<JsValue> {
    let found = store
        .read(|sql| {
            let rows = sql.query(
                "SELECT delivery FROM schedules WHERE template='daily_close' AND state='active' ORDER BY updated_at DESC LIMIT 1",
                &[],
            )?;
            rows.first().map(crate::sql::json).transpose()
        })
        .await?;
    let delivery = found.and_then(|row| row.get("delivery").cloned());
    Ok(delivery
        .filter(|delivery| *delivery != JsValue::Null)
        .unwrap_or(JsValue::Array(Vec::new())))
}

pub fn compare_close<'a>(
    sources: &'a CloseSources,
    project: &'a str,
    input: Comparison,
) -> Reply<'a, JsValue, crate::Error> {
    Box::pin(async move {
        let now = sources.store.context.clock.now_ms();
        let at = iso_string(now).unwrap_or_default();
        let mut activated = match &sources.automation {
            Some(automation) => automation.activated().await?,
            None => Vec::new(),
        };
        activated.retain(|line| line.project_id.as_deref().unwrap_or(&line.reference) == project);
        let only = Only {
            activated,
            project: project.to_owned(),
            source: sources.automation.clone(),
        };
        let close = DailyClose {
            store: sources.store.clone(),
            zone: sources.zone.clone(),
            automation: Some(Arc::new(only)),
            jira: sources.jira.clone(),
            workday_hours: Arc::new(|| None),
        };
        let run = RunContext {
            run_id: String::new(),
            schedule_id: String::new(),
            generation: 0.0,
            scheduled_for: at.clone(),
            scope: "portfolio".to_owned(),
            project_id: None,
            title: String::new(),
            params: JsValue::Object(Vec::new()),
            instructions: String::new(),
            covered_since: None,
            trigger: "manual".to_owned(),
            deferred_until: None,
            extend_from: None,
            cancel: Cancel::never(),
        };
        let package = close.package(&run).await?;
        let targets = delivery_in_force(&sources.store).await?;
        let snapshot = digest(&JsValue::from(&package));
        let zone = (sources.zone)();
        let preview = |synthesis: Option<&Value>, delivery: JsValue| {
            let draft = render(&package, synthesis, None, &snapshot, &zone);
            object([
                ("title", js(draft.title)),
                ("body", js(draft.body_md)),
                ("items", JsValue::Array(draft.items)),
                ("effects", JsValue::Array(draft.proposed_effects)),
                ("delivery", delivery),
            ])
        };
        let proposed = input
            .delivery
            .map(|targets| JsValue::Array(targets.into_iter().map(js).collect()));
        let current = preview(input.current.as_ref(), targets.clone());
        let proposed = preview(input.proposed.as_ref(), proposed.unwrap_or(targets));
        let gaps = package.get("gaps").map(JsValue::from);
        Ok(object([
            ("snapshot", js(snapshot.clone())),
            ("at", js(at.clone())),
            ("gaps", gaps.unwrap_or(JsValue::Array(Vec::new()))),
            ("current", current),
            ("proposed", proposed),
            ("external_sends", js(0)),
        ]))
    })
}
