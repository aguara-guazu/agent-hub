//! What the owner of the hub turns on and off.

use std::sync::Arc;

use hub_contracts::modules::{ModuleId, module_states};
use hub_js::JsValue;
use hub_memory::data::{Data, js, object};
use hub_memory::error::Result;
use hub_memory::{Request, Response, Switches};
use serde_json::json;

use super::{Answer, Endpoint, ok, quick, slow};
use crate::events::Scope;
use crate::hub::Hub;
use crate::input::{invalid, refuse};
use crate::store::{AUTOMATIONS, COLLABORATION, PRIORITY, Sql};
use crate::{jira_server, session};

const NOTIFY_CREATED: &str = "automations_notify_schedule_created";
const NOTIFY_DELIVERY: &str = "automations_notify_delivery";
const KEEP_AWAKE: &str = "automations_keep_awake";
const WORKDAY_HOURS: &str = "automations_workday_hours";
const DEFAULT_WORKDAY_HOURS: f64 = 8.0;

/// The setting of each switch of the automations.
const FLAGS: [(&str, &str); 4] = [
    ("automations_enabled", AUTOMATIONS),
    ("notify_schedule_created", NOTIFY_CREATED),
    ("notify_delivery", NOTIFY_DELIVERY),
    ("keep_awake", KEEP_AWAKE),
];

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/api/modules", modules),
    slow("PUT", "/api/modules/:id", save_module),
    quick("GET", "/api/collaboration", collaboration),
    slow("PUT", "/api/collaboration", save_collaboration),
    quick("GET", "/api/automations", automations),
    slow("PUT", "/api/automations", save_automations),
    quick("GET", "/api/automations/jira-server", jira),
    quick("PUT", "/api/automations/jira-server", save_jira),
];

fn as_owner<T>(
    hub: &Hub,
    request: &Request,
    refusal: &str,
    work: impl FnOnce(&Sql<'_>) -> Result<T>,
) -> Result<T> {
    hub.store.work(|sql| {
        if session::user(sql, &hub.signer, request)?.id != hub.owner {
            return refuse(403, refusal);
        }
        work(sql)
    })
}

const MODULES_REFUSAL: &str = "Los módulos pertenecen al dueño local del Hub";
const REFUSAL: &str = "La configuración pertenece al dueño local del hub";

/// The fields of the body, or nothing when it is not an object.
fn fields(request: &Request) -> Vec<(String, JsValue)> {
    match &request.body {
        Some(JsValue::Object(fields)) => fields
            .iter()
            .map(|(name, value)| (name.to_string_lossy(), value.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

/// Applies `changes` and tells the clients and the memory that `module` works another way.
async fn switch(hub: &Arc<Hub>, module: ModuleId) -> Result<()> {
    if let Some(memory) = hub.memory.opened().await {
        memory.registry.modules_changed(module).await?;
    }
    Ok(())
}

fn states(hub: &Hub) -> JsValue {
    let states = module_states(|module| hub.store.enabled(module));
    let mut states = Data::new(Some(&js(json!(states))));
    states.set("can_manage", true);
    states.into_value()
}

fn modules(hub: &Hub, request: &Request) -> Result<Response> {
    as_owner(hub, request, MODULES_REFUSAL, |_| Ok(()))?;
    ok(states(hub))
}

fn save_module(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let module = as_owner(&hub, &request, MODULES_REFUSAL, |sql| {
            let id = super::id(&request);
            let Some(module) = ModuleId::parse(id) else {
                return refuse(404, "Módulo desconocido");
            };
            let fields = fields(&request);
            let [(name, JsValue::Bool(on))] = fields.as_slice() else {
                return invalid("Se requiere enabled booleano");
            };
            if name != "enabled" {
                return invalid("Se requiere enabled booleano");
            }
            sql.set_switch(module.definition().setting, *on)?;
            sql.policy_changed(Scope::User, &hub.owner)?;
            Ok(module)
        })?;
        switch(&hub, module).await?;
        ok(states(&hub))
    })
}

fn collaborating(hub: &Hub) -> JsValue {
    object([
        ("enabled", js(hub.store.on(COLLABORATION))),
        ("priority_enabled", js(hub.store.on(PRIORITY))),
    ])
}

fn collaboration(hub: &Hub, request: &Request) -> Result<Response> {
    as_owner(hub, request, REFUSAL, |_| Ok(()))?;
    ok(collaborating(hub))
}

fn save_collaboration(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let switched = as_owner(&hub, &request, REFUSAL, |sql| {
            let fields = fields(&request);
            let mut switches = Vec::new();
            for (name, value) in &fields {
                let setting = match name.as_str() {
                    "enabled" => COLLABORATION,
                    "priority_enabled" => PRIORITY,
                    _ => return invalid("Se requiere enabled o priority_enabled booleano"),
                };
                let JsValue::Bool(on) = value else {
                    return invalid("Se requiere enabled o priority_enabled booleano");
                };
                switches.push((setting, *on));
            }
            if switches.is_empty() {
                return invalid("Se requiere enabled o priority_enabled booleano");
            }
            for (setting, on) in &switches {
                sql.set_switch(setting, *on)?;
            }
            sql.policy_changed(Scope::User, &hub.owner)?;
            Ok(switches
                .iter()
                .any(|(setting, _)| *setting == COLLABORATION))
        })?;
        if switched {
            switch(&hub, ModuleId::Agents).await?;
        }
        ok(collaborating(&hub))
    })
}

fn automation(hub: &Hub) -> JsValue {
    let hours = hub.store.setting(WORKDAY_HOURS);
    let hours = hours.and_then(|hours| hours.parse::<f64>().ok());
    let hours = hours.filter(|hours| (1.0..=24.0).contains(hours));
    let on = |name: &'static str, setting| (name, js(hub.store.on(setting)));
    object([
        on("automations_enabled", AUTOMATIONS),
        on("notify_schedule_created", NOTIFY_CREATED),
        on("notify_delivery", NOTIFY_DELIVERY),
        (
            "workday_hours",
            JsValue::Number(hours.unwrap_or(DEFAULT_WORKDAY_HOURS)),
        ),
        on("keep_awake", KEEP_AWAKE),
    ])
}

fn automations(hub: &Hub, request: &Request) -> Result<Response> {
    as_owner(hub, request, REFUSAL, |_| Ok(()))?;
    ok(automation(hub))
}

fn save_automations(hub: Arc<Hub>, request: Request) -> Answer {
    Box::pin(async move {
        let switched = as_owner(&hub, &request, REFUSAL, |sql| {
            let fields = fields(&request);
            if fields.is_empty() {
                return invalid("Se requiere al menos un ajuste");
            }
            let mut switched = false;
            for (name, value) in &fields {
                let flag = FLAGS.iter().find(|(flag, _)| flag == name);
                match (flag, value) {
                    (Some((_, setting)), JsValue::Bool(on)) => {
                        sql.set_switch(setting, *on)?;
                        switched |= *setting == AUTOMATIONS;
                    }
                    (None, JsValue::Number(hours))
                        if name == "workday_hours" && (1.0..=24.0).contains(hours) =>
                    {
                        sql.set_setting(WORKDAY_HOURS, &hub_js::format_number(*hours))?;
                    }
                    _ => return invalid(format!("Ajuste inválido: {name}")),
                }
            }
            if switched {
                sql.policy_changed(Scope::User, &hub.owner)?;
            }
            Ok(switched)
        })?;
        if switched {
            switch(&hub, ModuleId::Schedules).await?;
        }
        ok(automation(&hub))
    })
}

fn jira(hub: &Hub, request: &Request) -> Result<Response> {
    let selection = as_owner(hub, request, REFUSAL, |sql| {
        jira_server::selection(sql, &hub.owner)
    });
    ok(selection?)
}

fn save_jira(hub: &Hub, request: &Request) -> Result<Response> {
    let selection = as_owner(hub, request, REFUSAL, |sql| {
        let fields = fields(request);
        let id = match fields.as_slice() {
            [(name, JsValue::Null)] if name == "server_id" => None,
            [(name, JsValue::String(id))] if name == "server_id" => Some(id.to_string_lossy()),
            _ => return invalid("Se requiere server_id como texto o null"),
        };
        if let Err(refused) = jira_server::choose(sql, &hub.owner, id.as_deref())? {
            return invalid(refused);
        }
        jira_server::selection(sql, &hub.owner)
    });
    ok(selection?)
}
