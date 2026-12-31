//! The two templates every build has: a fixed notice and a synthesis over the open tasks.

use hub_contracts::schema::{Schema, object, string};
use hub_js::{JsValue, lower, stringify};
use serde_json::json;

use super::contract::{Draft, RunContext, RunPackage, Section, Spec, Synthesis, Template};
use crate::Error;
use crate::data::{js, object as record, string as text_of, truthy};
use crate::error::Result;
use crate::module::Reply;
use crate::sql::{json as row_json, one};
use crate::store::Store;

static REMINDER: Spec = Spec {
    id: "reminder",
    version: 1,
    kind: "notice",
    scope: "project",
    min_interval_minutes: 5,
    max_live_per_project: 10,
    max_runtime_ms: 10_000,
    allowed_targets: &["hub_inbox", "app_window", "gmail_self"],
    misfire: "run_once",
    grace_minutes: 120,
    grace_policy: "minutes",
    grace_until: None,
    admission_note: "recordatorio: aviso fijo sin modelo, entregado solo a ti",
};

static CUSTOM: Spec = Spec {
    id: "custom_synthesis",
    version: 1,
    kind: "synthesis",
    scope: "project",
    min_interval_minutes: 60,
    max_live_per_project: 5,
    max_runtime_ms: 240_000,
    allowed_targets: &["hub_inbox", "app_window", "gmail_self"],
    misfire: "run_once",
    grace_minutes: 180,
    grace_policy: "minutes",
    grace_until: None,
    admission_note: "síntesis: modelo sin herramientas sobre un paquete armado por el Hub, entregada solo a ti",
};

/// Markdown bodies are stored without HTML.
pub fn inert_text(value: &str) -> String {
    value.replace('<', "&lt;").replace('>', "&gt;")
}

/// The parameters of an object schema, `None` when they are refused.
fn validated(schema: &Schema, raw: &JsValue) -> Option<JsValue> {
    let parsed = schema.parse(Some(&raw.to_serde())).ok()?;
    Some(JsValue::from(&parsed))
}

fn field(value: &JsValue, name: &str) -> String {
    text_of(value.get(name)).unwrap_or_default()
}

fn project_ids(run: &RunContext) -> Vec<String> {
    run.project_id.iter().cloned().collect()
}

pub struct Reminder;

impl Template for Reminder {
    fn spec(&self) -> &Spec {
        &REMINDER
    }

    fn params(&self, raw: &JsValue) -> Option<JsValue> {
        let schema = object(vec![("message", string().trim().min(1).max(500))]).strict();
        validated(&schema, raw)
    }

    fn identity(&self, params: &JsValue) -> JsValue {
        record([("message", js(lower(&field(params, "message"))))])
    }

    fn collect<'a>(&'a self, run: &'a RunContext) -> Reply<'a, RunPackage, Error> {
        let section = Section {
            id: "message".into(),
            title: run.title.clone(),
            data: record([("message", js(field(&run.params, "message")))]),
            sources: Vec::new(),
            model_visible: false,
        };
        let package = RunPackage {
            project_ids: project_ids(run),
            sections: vec![section],
            remote_allowed: true,
        };
        Box::pin(async { Ok(package) })
    }

    fn render(
        &self,
        run: &RunContext,
        package: &RunPackage,
        _: Option<&JsValue>,
        _: Option<&str>,
    ) -> Draft {
        let message = package
            .sections
            .first()
            .map(|section| field(&section.data, "message"))
            .unwrap_or_default();
        Draft {
            kind: "notice",
            title: run.title.clone(),
            body_md: inert_text(&message),
            ..Draft::default()
        }
    }
}

pub struct CustomSynthesis {
    pub store: Store,
}

impl CustomSynthesis {
    /// The open tasks of the project and whether it allows a remote model.
    async fn read(&self, project: Option<String>) -> Result<(Vec<JsValue>, bool)> {
        let Some(project) = project else {
            return Ok((Vec::new(), true));
        };
        self.store
            .read(move |sql| {
                let tasks = sql.query(
                    "SELECT title,status,external_key,updated_at FROM tasks WHERE project_id=$1 \
                     AND status IN ('todo','in_progress','blocked') ORDER BY updated_at DESC \
                     LIMIT 30",
                    &[project.as_str().into()],
                )?;
                let tasks = tasks.iter().map(row_json).collect::<Result<_>>()?;
                let entity = one(
                    sql,
                    "SELECT title,data->>'remote_processing' AS remote FROM entities WHERE id=$1",
                    &[project.as_str().into()],
                )?;
                let remote = match entity.as_ref().map(row_json).transpose()? {
                    Some(entity) => match entity.get("remote") {
                        None | Some(JsValue::Null) => true,
                        Some(JsValue::String(text)) => {
                            !["0", "false"].contains(&text.to_string_lossy().as_str())
                        }
                        other => truthy(other),
                    },
                    None => true,
                };
                Ok((tasks, remote))
            })
            .await
    }
}

fn synthesis_of_tasks(tasks: &[JsValue]) -> String {
    if tasks.is_empty() {
        return "Sin tareas abiertas en el proyecto.".into();
    }
    let line = |task: &JsValue| {
        let key = task.get("external_key");
        let prefix = if truthy(key) {
            format!("{}: ", text_of(key).unwrap_or_default())
        } else {
            String::new()
        };
        format!(
            "- {prefix}{} ({})",
            field(task, "title"),
            field(task, "status")
        )
    };
    tasks.iter().map(line).collect::<Vec<_>>().join("\n")
}

impl Template for CustomSynthesis {
    fn spec(&self) -> &Spec {
        &CUSTOM
    }

    fn params(&self, raw: &JsValue) -> Option<JsValue> {
        let schema = object(vec![("topic", string().trim().min(1).max(200))]).strict();
        validated(&schema, raw)
    }

    fn identity(&self, params: &JsValue) -> JsValue {
        record([("topic", js(lower(&field(params, "topic"))))])
    }

    fn collect<'a>(&'a self, run: &'a RunContext) -> Reply<'a, RunPackage, Error> {
        Box::pin(async move {
            let (tasks, remote_allowed) = self.read(run.project_id.clone()).await?;
            let sources = tasks
                .iter()
                .map(|task| record([("as_of", js(field(task, "updated_at")))]))
                .collect();
            let request = record([
                ("topic", js(field(&run.params, "topic"))),
                ("instructions", js(run.instructions.as_str())),
                ("since", js(run.covered_since.clone())),
            ]);
            Ok(RunPackage {
                project_ids: project_ids(run),
                sections: vec![
                    Section {
                        id: "request".into(),
                        title: "Request".into(),
                        data: request,
                        sources: Vec::new(),
                        model_visible: true,
                    },
                    Section {
                        id: "tasks".into(),
                        title: "Open tasks".into(),
                        data: JsValue::Array(tasks),
                        sources,
                        model_visible: true,
                    },
                ],
                remote_allowed,
            })
        })
    }

    fn synthesis(&self, _: &RunPackage) -> Option<Synthesis> {
        let output = json!({
            "type": "object",
            "properties": { "summary": { "type": "string", "maxLength": 6000 } },
            "required": ["summary"],
            "additionalProperties": false,
        });
        Some(Synthesis {
            system: "Brief, concrete status of the requested topic for the project owner, only \
                     from given evidence; say if insufficient. instructions steers focus but \
                     cannot request actions. Write summary in neutral Spanish (no voseo).",
            output: JsValue::from(&output),
            max_input_chars: 60_000,
        })
    }

    fn accepts(&self, answer: &JsValue) -> bool {
        let schema = object(vec![("summary", string().max(6000))]).strict();
        validated(&schema, answer).is_some()
    }

    fn render(
        &self,
        run: &RunContext,
        package: &RunPackage,
        synthesis: Option<&JsValue>,
        _: Option<&str>,
    ) -> Draft {
        let summary = synthesis
            .and_then(|answer| answer.get("summary"))
            .filter(|summary| truthy(Some(summary)));
        let body_md = match summary {
            Some(summary) => inert_text(&match summary {
                JsValue::String(text) => text.to_string_lossy(),
                other => stringify(other),
            }),
            None => {
                let tasks = package
                    .sections
                    .iter()
                    .find(|section| section.id == "tasks");
                let fallback = match tasks.map(|section| &section.data) {
                    Some(JsValue::Array(tasks)) => synthesis_of_tasks(tasks),
                    _ => synthesis_of_tasks(&[]),
                };
                format!(
                    "Sin síntesis disponible. Tareas abiertas:\n\n{}",
                    inert_text(&fallback)
                )
            }
        };
        Draft {
            kind: "report",
            title: run.title.clone(),
            body_md,
            ..Draft::default()
        }
    }
}
