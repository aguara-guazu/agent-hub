//! Brings to the catalog the tools a server publishes.
//!
//! A tool that changes what it says it does is kept from the clients until the person looks at it:
//! an approved server could change it later. A server that does not answer loses nothing.

use hub_contracts::collaboration::is_collaboration_tool;
use hub_contracts::modules::operation_modules;
use hub_js::JsValue;
use hub_memory::error::Result;

use crate::hashing;
use crate::naming::exposed_name;
use crate::store::{COLLABORATION, Fields, MEMORY_SERVER, Server, Sql, column};

const DEFINITION_CHANGED: &str = "la definicion cambio desde la ultima aprobacion";
/// The row stays, with the rules that name it.
pub const TOOL_MISSING: &str = "el server dejo de ofrecer esta herramienta";

pub struct Discovered {
    pub name: String,
    pub title: String,
    pub description: String,
    pub input_schema: JsValue,
}

pub fn failed(sql: &Sql<'_>, server: &Server, error: &str) -> Result<()> {
    let fields = vec![("last_probe_error", error.to_owned().into())];
    sql.update_server(&server.id, fields)
}

pub fn apply(sql: &Sql<'_>, server: &Server, tools: &[Discovered]) -> Result<()> {
    // The definitions of the memory come with the program, which the person installed.
    let own = sql.setting(MEMORY_SERVER).as_deref() == Some(server.id.as_str());
    let known = sql.tools_of_server(&server.id)?;
    let mut taken = sql.taken_names(&server.user_id, &server.id)?;
    taken.extend(known.iter().map(|tool| tool.exposed_name.clone()));
    let mut hashes = Vec::new();
    for tool in tools {
        let hash = hashing::definition(&tool.name, &tool.description, &tool.input_schema);
        hashes.push(hash.clone());
        let known = known.iter().find(|known| known.name == tool.name);
        let mut fields: Fields = vec![
            ("title", tool.title.clone().into()),
            ("description", tool.description.clone().into()),
            column("input_schema", &tool.input_schema),
            ("definition_hash", hash.clone().into()),
        ];
        if known.is_none_or(|known| known.exposed_name.is_empty()) {
            let name = exposed_name(&server.slug, &tool.name, &taken);
            taken.insert(name.clone());
            fields.push(("exposed_name", name.into()));
        }
        let Some(known) = known else {
            sql.insert_tool(&server.id, &tool.name, fields)?;
            continue;
        };
        let changed = !known.definition_hash.is_empty() && known.definition_hash != hash;
        let reason = known.quarantine_reason.as_str();
        if changed && !own {
            fields.push(("quarantined", true.into()));
            fields.push(("quarantine_reason", DEFINITION_CHANGED.to_owned().into()));
        } else if reason == TOOL_MISSING || (own && reason == DEFINITION_CHANGED) {
            fields.push(("quarantined", false.into()));
            fields.push(("quarantine_reason", String::new().into()));
        }
        sql.update_tool(&known.id, fields)?;
    }
    for gone in &known {
        if gone.quarantined || tools.iter().any(|tool| tool.name == gone.name) {
            continue;
        }
        // The memory does not publish the tools of what is off: they come back as they were.
        let off = operation_modules(&gone.name)
            .iter()
            .any(|id| !sql.module(*id))
            || (is_collaboration_tool(&gone.name) && !sql.on(COLLABORATION));
        if own && off {
            continue;
        }
        let fields = vec![
            ("quarantined", true.into()),
            ("quarantine_reason", TOOL_MISSING.to_owned().into()),
        ];
        sql.update_tool(&gone.id, fields)?;
    }
    let fields = vec![
        ("definition_hash", hashing::tools(hashes).into()),
        ("last_probe_error", String::new().into()),
    ];
    sql.update_server(&server.id, fields)
}
