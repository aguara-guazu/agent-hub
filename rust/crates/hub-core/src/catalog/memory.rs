//! The server of the memory and the skills that go with it, in the catalog of the person.

use std::collections::HashSet;

use hub_js::JsValue;
use hub_memory::data::{js, object};
use hub_memory::error::Result;
use hub_memory::registry::published;
use hub_memory::skills::{
    COLLABORATION, GOOGLE_SETUP, LOCAL_COLLABORATION, MEMORY, REPORT_HUB_ISSUE, RESPONSABILIDAD,
    Skill,
};

use super::factory::{self, Factory};
use super::reconcile::{self, Discovered};
use crate::store::{Fields, MEMORY_SERVER, NewServer, Sql, column};

/// Prefix of the settings of each skill.
const SKILLS: [(&str, Skill); 6] = [
    ("memory_skill", MEMORY),
    ("collaboration_skill", COLLABORATION),
    ("local_collaboration_skill", LOCAL_COLLABORATION),
    ("responsabilidad_skill", RESPONSABILIDAD),
    ("google_setup_skill", GOOGLE_SETUP),
    ("hub_issue_skill", REPORT_HUB_ISSUE),
];

fn text(tool: &JsValue, name: &str) -> String {
    hub_memory::data::string(tool.get(name)).unwrap_or_default()
}

fn tools() -> Vec<Discovered> {
    let tools = published().iter().map(|tool| Discovered {
        name: text(tool, "name"),
        title: text(tool, "name"),
        description: text(tool, "description"),
        input_schema: tool.get("inputSchema").cloned().unwrap_or(JsValue::Null),
    });
    tools.collect()
}

/// Adds the server or brings it up to date: the port and the credential may have changed. The one
/// the person deleted is not added again.
pub fn register(sql: &Sql<'_>, owner: &str, url: &str, credential: &str) -> Result<()> {
    let installed = sql.setting(MEMORY_SERVER).filter(|id| !id.is_empty());
    let place = || -> Fields {
        let secrets = object([("Authorization", js(credential))]);
        vec![
            ("url", url.to_owned().into()),
            column("secret_refs", &secrets),
        ]
    };
    let id = match installed {
        Some(id) if sql.server(&id)?.is_none() => return Ok(()),
        Some(id) => {
            sql.update_server(&id, place())?;
            id
        }
        None => {
            let taken = sql.servers_of_user(owner)?;
            let taken: HashSet<_> = taken.into_iter().map(|server| server.slug).collect();
            let mut slug = MEMORY.slug.to_owned();
            let mut number = 2;
            while taken.contains(&slug) {
                slug = format!("{}-{number}", MEMORY.slug);
                number += 1;
            }
            let own = |name, text: &str| (name, text.to_owned().into());
            let mut fields = vec![
                own("display_name", "Memoria de proyectos"),
                own(
                    "description",
                    "Proyectos, reuniones, documentos y conocimiento local con evidencia.",
                ),
                own("transport", "http"),
            ];
            fields.extend(place());
            let id = sql.insert_server(NewServer {
                user_id: owner,
                slug: &slug,
                fields,
            })?;
            sql.set_setting(MEMORY_SERVER, &id)?;
            id
        }
    };
    if let Some(server) = sql.server(&id)? {
        reconcile::apply(sql, &server, &tools())?;
    }
    sql.set_setting("memory_catalog_installed", "1")?;
    for (key, skill) in &SKILLS {
        let factory = Factory {
            slug: skill.slug,
            display_name: skill.display_name,
            description: skill.description,
            body: skill.body,
        };
        factory::apply(sql, owner, key, &factory)?;
    }
    Ok(())
}
