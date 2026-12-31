//! The status of one project as a template: collected, narrated by a model when it may and stored
//! as a snapshot with the artifact.

use std::sync::LazyLock;

use hub_contracts::schema::{Schema, object};
use hub_js::JsValue;
use serde_json::{Value, json};

use super::brief::project_block;
use super::{SYNTHESIS_INPUT, section};
use crate::Error;
use crate::module::Reply;
use crate::schedules::admin::Zone;
use crate::schedules::contract::{Draft, RunContext, RunPackage, Spec, Synthesis, Template};
use crate::schedules::status;
use crate::store::Store;

static STATUS: Spec = Spec {
    id: "project_status",
    version: 1,
    kind: "synthesis",
    scope: "project",
    min_interval_minutes: 60,
    max_live_per_project: 1,
    max_runtime_ms: 600_000,
    allowed_targets: &["hub_inbox", "app_window"],
    misfire: "run_once",
    grace_minutes: 120,
    grace_policy: "minutes",
    grace_until: None,
    admission_note: "plantilla status: síntesis sin herramientas del estado del proyecto; entrega \
                     solo a ti",
};

static NONE: LazyLock<Schema> = LazyLock::new(|| object(Vec::new()).strict());

pub struct ProjectStatus {
    pub store: Store,
    pub zone: Zone,
}

fn inputs(package: &RunPackage) -> Value {
    super::data_of(package, "status_inputs")
}

impl Template for ProjectStatus {
    fn spec(&self) -> &Spec {
        &STATUS
    }

    fn params(&self, raw: &JsValue) -> Option<JsValue> {
        let parsed = NONE.parse(Some(&raw.to_serde())).ok()?;
        Some(JsValue::from(&parsed))
    }

    fn identity(&self, _: &JsValue) -> JsValue {
        JsValue::Object(Vec::new())
    }

    fn collect<'a>(&'a self, run: &'a RunContext) -> Reply<'a, RunPackage, Error> {
        Box::pin(async move {
            let project = run.project_id.as_deref().unwrap_or_default();
            // Facts are filtered as for a remote model: the engine is chosen after collecting.
            let covered = run.covered_since.clone();
            let inputs = status::collect_inputs(&self.store, project, true, covered).await?;
            let now = inputs["now"].as_str().unwrap_or_default();
            Ok(RunPackage {
                project_ids: vec![project.to_owned()],
                sections: vec![section(
                    "status_inputs",
                    "Project status",
                    &inputs,
                    now,
                    true,
                )],
                remote_allowed: inputs["project"]["remote_processing"] == true,
            })
        })
    }

    fn synthesis(&self, package: &RunPackage) -> Option<Synthesis> {
        status::has_activity(&inputs(package)).then(|| Synthesis {
            system: status::SYSTEM,
            output: JsValue::from(&status::output_schema()),
            max_input_chars: SYNTHESIS_INPUT,
        })
    }

    fn accepts(&self, answer: &JsValue) -> bool {
        status::parsed(answer).is_some()
    }

    fn render(
        &self,
        _: &RunContext,
        package: &RunPackage,
        synthesis: Option<&JsValue>,
        model: Option<&str>,
    ) -> Draft {
        let inputs = inputs(package);
        let reason = if !package.remote_allowed {
            "remote_excluded"
        } else if !status::has_activity(&inputs) {
            "no_activity"
        } else {
            "model_failed"
        };
        let answer = synthesis.and_then(status::parsed);
        let draft = status::finish(&inputs, answer, model, reason);
        let title = inputs["project"]["title"].as_str().unwrap_or_default();
        let mut snapshot = draft.clone();
        snapshot["version"] = json!(0);
        let now = inputs["now"].as_str().unwrap_or_default();
        let block = project_block(title, &snapshot, now, &(self.zone)());
        Draft {
            kind: "status",
            title: format!("Status · {title}"),
            body_md: format!("# Status · {title}\n\n{block}"),
            snapshots: vec![status::writer(draft)],
            ..Draft::default()
        }
    }
}
