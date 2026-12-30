//! The agent tools and the owner routes of the per-project activation. None of the routes is an
//! agent operation.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::{check, issue_field, parse};
use hub_contracts::memory::id;
use hub_contracts::schema::{Failure, Schema, array, boolean, number, object, string};
use hub_js::JsValue;
use serde_json::{Value, json};

use super::activation::{Activation, Activator, Requested};
use super::automation::{ACTIVATE, DELEGATION, PUSH_PROPOSE, STATUS, channel_schema};
use super::operations::Schedules;
use crate::data::Data;
use crate::error::{Error, Result};
use crate::module::{Access, Call, Request, Response, Route};

pub(super) const AUTOMATION: &str = "/api/memory/projects/:id/automation";
pub(super) const REPOSITORIES: &str = "/api/memory/projects/:id/repositories";
pub(super) const ONE_REPOSITORY: &str = "/api/memory/projects/:id/repositories/:repoId";
pub(super) const BRANCHES: &str = "/api/memory/projects/:id/repositories/branches";

pub(super) const fn route(method: &'static str, path: &'static str) -> Route {
    Route::new(method, path, Access::Session)
}

fn branches() -> Schema {
    array(string().min(1).max(200)).max(50)
}

fn repository() -> Schema {
    object(vec![
        ("repo_path", string().min(1).max(4000)),
        ("remote_name", string().min(1).max(64).optional()),
        ("allowed_branches", branches()),
    ])
    .strict()
}

static ACTIVATION: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("enabled", boolean()),
        ("expected_version", number().int().min(1).nullable()),
        ("channel_id", id().nullable()),
        ("channel", channel_schema().optional()),
        ("document", DELEGATION.clone().optional()),
    ])
    .strict()
});
static REPOSITORY: LazyLock<Schema> = LazyLock::new(repository);
static PATCH: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("remote_name", string().min(1).max(64).optional()),
        ("allowed_branches", branches()),
    ])
    .strict()
});
static REPLACEMENT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("repositories", array(repository()).max(20)),
        (
            "expected_ids_digest",
            string().min(64).max(64).regex(r"^[a-f0-9]+$"),
        ),
    ])
    .strict()
});
static PROJECT: LazyLock<Schema> = LazyLock::new(|| object(vec![("id", id())]).strict());
static MEMBER: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("id", id()), ("repoId", string().min(1).max(200))]).strict());
static LOOKUP: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("repo_path", string().min(1).max(4000))]).strict());

fn text(input: &Value, key: &str) -> Option<String> {
    input[key].as_str().map(str::to_owned)
}

fn given(input: &Value, key: &str) -> String {
    text(input, key).unwrap_or_default()
}

fn requested(entry: &Value) -> Requested {
    let allowed = entry["allowed_branches"].as_array().into_iter().flatten();
    Requested {
        repo_path: given(entry, "repo_path"),
        remote_name: text(entry, "remote_name"),
        allowed_branches: allowed
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    }
}

fn sent(request: &Request, schema: &Schema) -> Result<Value> {
    let body = request.body.as_ref().map(JsValue::to_serde);
    Ok(parse(schema, body.as_ref())?)
}

fn params(request: &Request, schema: &Schema) -> Result<Value> {
    let params = request
        .params
        .iter()
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    Ok(parse(schema, Some(&Value::Object(params)))?)
}

fn project(request: &Request) -> Result<String> {
    Ok(given(&params(request, &PROJECT)?, "id"))
}

/// A rejected delegation document carries its own code, so the app can point at the field.
fn activation(request: &Request) -> Result<Value> {
    let body = request.body.as_ref().map(JsValue::to_serde);
    if let Err(Failure::Invalid(issues)) = ACTIVATION.parse(body.as_ref()) {
        let field = issue_field(&issues, None);
        if field
            .as_deref()
            .is_some_and(|field| field.starts_with("document."))
        {
            let message = "El documento de delegación no es válido.";
            let mut error = ContractError::coded(422, message, "invalid_document");
            error.field = field;
            return Err(Error::Refused(error));
        }
    }
    sent(request, &ACTIVATION)
}

impl Schedules {
    pub(super) async fn automation_tool(&self, call: Call) -> Result<JsValue> {
        let agent = call.caller.agent;
        let agent = agent.filter(|agent| !agent.agent_id.is_empty());
        check(agent.is_some(), "Solo los agentes usan esta operación", 403)?;
        let agent = agent.ok_or_else(ContractError::internal)?;
        let raw = match &call.raw {
            None | Some(JsValue::Null) => json!({}),
            Some(raw) => raw.to_serde(),
        };
        let activations = &self.automation;
        match call.operation.as_str() {
            "project_automation_status" => {
                let input: Value = parse(&STATUS, Some(&raw))?;
                let project = given(&input, "project_id");
                let mut view = Data::new(Some(&activations.view(&project).await?));
                let candidates = activations.open_push_candidates(&project).await?;
                view.put("push_candidates".into(), candidates);
                Ok(view.into_value())
            }
            "push_propose" => {
                let input: Value = parse(&PUSH_PROPOSE, Some(&raw))?;
                let key = text(&input, "session_key");
                activations
                    .propose_push(
                        &agent,
                        key.as_deref(),
                        &given(&input, "project_id"),
                        &given(&input, "repo_path"),
                        &given(&input, "branch"),
                        &given(&input, "local_sha"),
                        &given(&input, "reason"),
                    )
                    .await
            }
            _ => {
                let input: Value = parse(&ACTIVATE, Some(&raw))?;
                let activator = Activator::Agent(agent, text(&input, "session_key"));
                let asked = Activation {
                    project_id: given(&input, "project_id"),
                    enabled: input["enabled"] == true,
                    delegation: input.get("delegation").map(JsValue::from),
                    instruction: text(&input, "human_instruction"),
                    channel: input.get("channel").map(JsValue::from),
                    channel_id: None,
                    expected_version: Some(input["expected_version"].as_f64()),
                };
                activations.activate(activator, asked).await
            }
        }
    }

    pub(super) async fn automation_route(
        &self,
        route: &'static Route,
        request: Request,
    ) -> Result<Response> {
        let activations = &self.automation;
        let answer = match (route.method, route.path) {
            ("GET", AUTOMATION) => activations.view(&project(&request)?).await?,
            ("PUT", AUTOMATION) => {
                let owner = request.actor.clone().unwrap_or_default();
                let input = activation(&request)?;
                let enabled = input["enabled"] == true;
                if enabled && input.get("document").is_none() {
                    let message = "Activar un proyecto requiere el documento de delegación.";
                    let mut error = ContractError::coded(422, message, "invalid_document");
                    error.field = Some("document".to_owned());
                    return Err(Error::Refused(error));
                }
                let asked = Activation {
                    project_id: project(&request)?,
                    enabled,
                    delegation: input.get("document").map(JsValue::from),
                    instruction: None,
                    channel: input.get("channel").map(JsValue::from),
                    channel_id: text(&input, "channel_id"),
                    expected_version: Some(input["expected_version"].as_f64()),
                };
                let answer = activations.activate(Activator::Human(owner), asked).await?;
                let mut view = Data::new(Some(&answer));
                for hidden in ["schedules", "plans", "coordinator_state", "changed"] {
                    view.remove(hidden);
                }
                view.into_value()
            }
            ("POST", REPOSITORIES) => {
                let project = project(&request)?;
                let input = sent(&request, &REPOSITORY)?;
                activations
                    .add_repository(&project, requested(&input))
                    .await?
            }
            ("PUT", ONE_REPOSITORY) => {
                let member = params(&request, &MEMBER)?;
                let input = sent(&request, &PATCH)?;
                let patch = requested(&input);
                activations
                    .update_repository(
                        &given(&member, "id"),
                        &given(&member, "repoId"),
                        patch.remote_name,
                        patch.allowed_branches,
                    )
                    .await?
            }
            ("DELETE", ONE_REPOSITORY) => {
                let member = params(&request, &MEMBER)?;
                activations
                    .remove_repository(&given(&member, "id"), &given(&member, "repoId"))
                    .await?
            }
            ("PUT", REPOSITORIES) => {
                let input = sent(&request, &REPLACEMENT)?;
                let entries = input["repositories"].as_array().into_iter().flatten();
                let digest = given(&input, "expected_ids_digest");
                activations
                    .replace_repositories(
                        &project(&request)?,
                        entries.map(requested).collect(),
                        &digest,
                    )
                    .await?
            }
            ("GET", BRANCHES) => {
                let project = project(&request)?;
                let input: Value = parse(&LOOKUP, Some(&request.query.to_serde()))?;
                activations
                    .branches(&project, &given(&input, "repo_path"))
                    .await?
            }
            _ => return Err(Error::Refused(ContractError::internal())),
        };
        Ok(Response::json(200, answer))
    }
}
