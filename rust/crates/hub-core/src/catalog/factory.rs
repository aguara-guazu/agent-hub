//! The skills that come with the program.
//!
//! Each keeps in the settings the id of its row and the hash of the last text distributed. A copy
//! the person edited is not touched, and one they deleted is not added again.

use hub_memory::error::Result;

use crate::catalog::starter::SERVERS;
use crate::hashing;
use crate::store::{NewSkill, Sql};

pub struct Factory<'a> {
    pub slug: &'a str,
    pub display_name: &'a str,
    pub description: &'a str,
    pub body: &'a str,
}

/// Adds the skill or brings it up to date. `true` when something changed.
pub fn apply(sql: &Sql<'_>, owner: &str, key: &str, skill: &Factory<'_>) -> Result<bool> {
    let (id_key, hash_key) = (format!("{key}_id"), format!("{key}_hash"));
    let hash = hashing::skill(skill.display_name, skill.description, skill.body);
    let Some(id) = sql.setting(&id_key).filter(|id| !id.is_empty()) else {
        let mut slug = skill.slug.to_owned();
        let mut number = 2;
        while sql.skill_by_slug(owner, &slug)?.is_some() {
            slug = format!("{}-{number}", skill.slug);
            number += 1;
        }
        let id = sql.insert_skill(NewSkill {
            user_id: owner,
            slug: &slug,
            display_name: skill.display_name,
            description: skill.description,
            body: skill.body,
            content_hash: &hash,
            external: None,
        })?;
        sql.set_setting(&id_key, &id)?;
        sql.set_setting(&hash_key, &hash)?;
        return Ok(true);
    };
    let distributed = sql.setting(&hash_key);
    let outdated = sql
        .skill(&id)?
        .filter(|row| Some(&row.content_hash) == distributed.as_ref() && row.content_hash != hash);
    let Some(row) = outdated else {
        return Ok(false);
    };
    let fields = vec![
        ("display_name", skill.display_name.to_owned().into()),
        ("description", skill.description.to_owned().into()),
        ("body", skill.body.to_owned().into()),
        ("version", (row.version + 1).into()),
        ("content_hash", hash.clone().into()),
    ];
    sql.update_skill(&id, fields)?;
    sql.set_setting(&hash_key, &hash)?;
    Ok(true)
}

/// The skill that teaches a client to use what the hub gives it.
pub fn apply_agent_hub(sql: &Sql<'_>, owner: &str) -> Result<bool> {
    let servers = SERVERS.iter().map(|server| {
        let (name, slug, description) = (server.name, server.slug, server.description);
        format!("- **{name}** (`{slug}`): {description}")
    });
    let servers = servers.collect::<Vec<_>>().join("\n");
    let skill = Factory {
        slug: "agent-hub",
        display_name: "Usar Agent Hub",
        description: "Using Agent Hub tools via the hub MCP server: naming, turned-off or \
                      unauthorized tools, preferred source per topic. For AWS (services, limits, \
                      pricing, APIs, regions, CDK, CloudFormation, Well-Architected) use AWS \
                      Knowledge first if available, else web search.",
        body: &include_str!("agent-hub.md").replace("{servers}", &servers),
    };
    apply(sql, owner, "hub_skill", &skill)
}
