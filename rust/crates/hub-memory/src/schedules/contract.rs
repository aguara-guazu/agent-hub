//! What the scheduler shares with its templates and with the effects of the core.

use std::sync::Arc;

use hub_contracts::memory::instant;
use hub_contracts::schema::{Schema, array, number, object, one_of, string, variants};
use hub_js::JsValue;
use hub_store::Transaction;

use crate::cancel::Cancel;
use crate::error::Result;
use crate::module::Reply;

pub const TEMPLATES: [&str; 6] = [
    "reminder",
    "custom_synthesis",
    "daily_brief",
    "daily_close",
    "project_status",
    "team_health",
];
pub const TARGETS: [&str; 4] = ["hub_inbox", "app_window", "gmail_self", "slack_self"];
pub const STATES: [&str; 5] = ["active", "paused", "cancelled", "expired", "completed"];
pub const RUN_STATES: [&str; 10] = [
    "pending",
    "running",
    "deferred",
    "succeeded",
    "partial",
    "failed",
    "uncertain",
    "skipped",
    "cancelled",
    "interrupted",
];

/// Identities the core registers for the profiles of a run; they never administer schedules.
pub const RUN_PROFILE_CLIS: [&str; 2] = ["hub_run_action", "hub_effects"];

pub(super) fn recurrence_schema() -> Schema {
    let time = string().regex(r"^([01]\d|2[0-3]):[0-5]\d$");
    let day = number().int().min(1).max(7);
    variants(
        "type",
        vec![
            object(vec![("type", one_of(&["once"])), ("at", instant())]).strict(),
            object(vec![
                ("type", one_of(&["daily"])),
                ("time", time),
                ("weekdays", array(day).min(1).max(7).optional()),
            ])
            .strict(),
            object(vec![
                ("type", one_of(&["interval"])),
                ("minutes", number().int().min(5).max(10080)),
            ])
            .strict(),
        ],
    )
}

/// The fixed properties of a template.
#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub id: &'static str,
    pub version: u32,
    /// `notice` or `synthesis`.
    pub kind: &'static str,
    /// `project`, or `owner` for those that gather every activated project.
    pub scope: &'static str,
    pub min_interval_minutes: i64,
    pub max_live_per_project: u32,
    pub max_runtime_ms: i64,
    pub allowed_targets: &'static [&'static str],
    /// `run_once` or `skip`.
    pub misfire: &'static str,
    pub grace_minutes: i64,
    /// `minutes`, `until_next` or `until_local_time`.
    pub grace_policy: &'static str,
    pub grace_until: Option<&'static str>,
    pub admission_note: &'static str,
}

/// The occurrence a template collects and renders.
#[derive(Clone, Debug)]
pub struct RunContext {
    pub run_id: String,
    pub schedule_id: String,
    pub generation: f64,
    pub scheduled_for: String,
    pub scope: String,
    pub project_id: Option<String>,
    pub title: String,
    pub params: JsValue,
    pub instructions: String,
    pub covered_since: Option<String>,
    pub trigger: String,
    /// Set when the run waited for quota or for the machine to wake.
    pub deferred_until: Option<String>,
    /// Set when the previous occurrence of an end-of-day template was skipped.
    pub extend_from: Option<String>,
    pub cancel: Cancel,
}

#[derive(Clone, Debug)]
pub struct Section {
    pub id: String,
    pub title: String,
    pub data: JsValue,
    /// Objects with `as_of` and, when known, `entity_id` or `task_id`.
    pub sources: Vec<JsValue>,
    /// Only these reach a model; the others are for rendering.
    pub model_visible: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RunPackage {
    pub project_ids: Vec<String>,
    pub sections: Vec<Section>,
    pub remote_allowed: bool,
}

/// A row written in the transaction of the artifact.
pub type Writer = Box<dyn FnOnce(&Transaction<'_>) -> Result<()> + Send>;
/// A snapshot written with the artifact, which answers its version.
pub type Snapshot = Box<dyn FnOnce(&Transaction<'_>) -> Result<f64> + Send>;

#[derive(Default)]
pub struct Draft {
    /// `notice`, `brief`, `close`, `status` or `report`.
    pub kind: &'static str,
    pub title: String,
    pub body_md: String,
    /// Public items: `ordinal`, `kind`, `project_id`, `summary` and what identifies them.
    pub items: Vec<JsValue>,
    pub snapshot_refs: Vec<JsValue>,
    /// `{ordinal, effect}` of the items that execute something.
    pub proposed_effects: Vec<JsValue>,
    /// Projects and the snapshot of each.
    pub snapshots: Vec<(String, Snapshot)>,
    pub writers: Vec<Writer>,
}

/// What a model is asked for, over the sections it may see.
#[derive(Clone, Debug)]
pub struct Synthesis {
    pub system: &'static str,
    pub output: JsValue,
    pub max_input_chars: usize,
}

pub trait Template: Send + Sync {
    fn spec(&self) -> &Spec;

    /// The validated parameters; `None` when they are not those of the template.
    fn params(&self, raw: &JsValue) -> Option<JsValue>;

    /// Feeds the key of the goal, so it holds neither times nor ids.
    fn identity(&self, params: &JsValue) -> JsValue;

    fn collect<'a>(&'a self, run: &'a RunContext) -> Reply<'a, RunPackage, crate::Error>;

    /// `None` when the template, or this package, needs no model.
    fn synthesis(&self, _package: &RunPackage) -> Option<Synthesis> {
        None
    }

    fn render(&self, run: &RunContext, package: &RunPackage, synthesis: Option<&JsValue>) -> Draft;

    /// Whether an answer has the form [`Template::synthesis`] asked for.
    fn accepts(&self, _answer: &JsValue) -> bool {
        true
    }
}

pub type Templates = Vec<Arc<dyn Template>>;

/// A line of what the person has to attend to.
#[derive(Clone, Debug)]
pub struct AttentionLine {
    pub reference: String,
    pub summary: String,
    pub at: String,
    pub project_id: Option<String>,
    pub effect: Option<JsValue>,
    pub kind: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct DeliveryReceipt {
    /// `sent`, `failed`, `uncertain` or `skipped`.
    pub state: String,
    pub outbox_ref: Option<String>,
    pub error_code: Option<String>,
}

/// Whether an outside target can receive a delivery now.
#[derive(Clone, Debug)]
pub struct Availability {
    pub available: bool,
    pub reason: Option<String>,
    /// The account of the person it would go to.
    pub destination: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Availabilities {
    pub gmail_self: Availability,
    pub slack_self: Availability,
}

impl Availabilities {
    pub fn not_connected() -> Self {
        let missing = Availability {
            available: false,
            reason: Some("not_connected".into()),
            destination: None,
        };
        Self {
            gmail_self: missing.clone(),
            slack_self: missing,
        }
    }

    pub fn of(&self, target: &str) -> Option<&Availability> {
        match target {
            "gmail_self" => Some(&self.gmail_self),
            "slack_self" => Some(&self.slack_self),
            _ => None,
        }
    }
}

/// What a request for a decision is prepared with.
#[derive(Clone, Debug)]
pub struct DecisionRequest {
    pub run_id: String,
    pub artifact_id: String,
    pub owner_id: String,
    pub project_ids: Vec<String>,
    /// The public items, each with its `effect`.
    pub items: Vec<JsValue>,
    pub expires_at: String,
}

/// Why the decision module refused an artifact for good.
#[derive(Debug)]
pub enum Refusal {
    /// Its authority is gone.
    HubRestart,
    /// Nothing in it can be acted on.
    DeliveryUnavailable,
    Other(crate::Error),
}

/// The effects of the core: deliveries outside the Hub, decisions and the actions they approve.
pub trait Effects: Send + Sync {
    fn available(&self) -> Reply<'_, Availabilities, crate::Error>;

    fn deliver<'a>(
        &'a self,
        delivery_id: &'a str,
        run_id: &'a str,
        artifact_id: &'a str,
        target: &'a str,
        generation: f64,
    ) -> Reply<'a, DeliveryReceipt, crate::Error>;

    /// The reference of the request; the same run gives the same one.
    fn prepare_decision(&self, request: DecisionRequest) -> Reply<'_, String, Refusal>;

    /// Revokes every request with something awaiting approval or dispatch; how many.
    fn revoke_all(&self) -> Reply<'_, usize, crate::Error>;

    /// One cycle of reading replies and expiring requests: the counts of what happened.
    fn reply_tick(&self) -> Reply<'_, Option<JsValue>, crate::Error>;

    /// Executes the approved intentions that are ready: the counts of what happened.
    fn action_tick(&self) -> Reply<'_, Option<JsValue>, crate::Error>;

    /// Replies awaiting the person.
    fn pending_responses(&self) -> Reply<'_, Vec<AttentionLine>, crate::Error>;

    /// Approved items that never reached the executor.
    fn carryover_items(&self) -> Reply<'_, Vec<AttentionLine>, crate::Error>;
}

/// The teams the scheduler and the activation of a project move.
pub trait Teams: Send + Sync {
    /// Closes every open derived plan; the ids that stopped and those that stayed uncertain.
    fn close_all_derived<'a>(&'a self, reason: &'a str) -> Reply<'a, JsValue, crate::Error>;
    fn close_derived_for_project<'a>(
        &'a self,
        project: &'a str,
        reason: &'a str,
    ) -> Reply<'a, JsValue, crate::Error>;
    fn ensure_project_leader<'a>(&'a self, project: &'a str) -> Reply<'a, (), crate::Error>;
    fn retire_project_leader<'a>(&'a self, project: &'a str) -> Reply<'a, (), crate::Error>;
}
