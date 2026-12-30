use std::collections::HashSet;

use hub_contracts::core::{ServerAuth, SkillSource, Transport, now_iso};
use hub_js::JsValue;
use rusqlite::Row;
use rusqlite::types::Value;

use super::{Fields, Result, Sql, flag, list, map, maybe, stored, text};

/// An MCP server of the person. The lists and maps are kept as they were sent.
#[derive(Clone, Debug)]
pub struct Server {
    pub id: String,
    pub user_id: String,
    pub slug: String,
    pub display_name: String,
    pub description: String,
    pub transport: Transport,
    pub command: String,
    pub args: JsValue,
    pub env: JsValue,
    pub cwd: String,
    pub url: String,
    pub headers: JsValue,
    pub secret_refs: JsValue,
    pub requires_host_access: bool,
    pub container_image: String,
    pub allow_hosts: JsValue,
    pub allow_ports: JsValue,
    pub read_mounts: JsValue,
    pub write_mounts: JsValue,
    pub definition_hash: String,
    pub last_probe_error: String,
    pub auth: ServerAuth,
    pub deleted_at: Option<String>,
}

pub struct NewServer<'a> {
    pub user_id: &'a str,
    pub slug: &'a str,
    /// The other columns; the ones left out keep their default.
    pub fields: Fields,
}

#[derive(Clone, Debug)]
pub struct Tool {
    pub id: String,
    pub server_id: String,
    pub name: String,
    pub exposed_name: String,
    pub title: String,
    pub description: String,
    pub input_schema: JsValue,
    pub definition_hash: String,
    pub quarantined: bool,
    pub quarantine_reason: String,
}

#[derive(Clone, Debug)]
pub struct Skill {
    pub id: String,
    pub user_id: String,
    pub slug: String,
    pub display_name: String,
    pub description: String,
    pub body: String,
    pub version: i64,
    pub content_hash: String,
    pub source: SkillSource,
    /// Folder of an external skill, and what `npx skills` says of its origin.
    pub source_path: String,
    pub source_ref: String,
    pub deleted_at: Option<String>,
}

#[derive(Clone, Copy, Default)]
pub struct NewSkill<'a> {
    pub user_id: &'a str,
    pub slug: &'a str,
    pub display_name: &'a str,
    pub description: &'a str,
    pub body: &'a str,
    pub content_hash: &'a str,
    pub external: Option<External<'a>>,
}

/// Where the daemon of a machine found a skill.
#[derive(Clone, Copy)]
pub struct External<'a> {
    pub path: &'a str,
    pub reference: &'a str,
    pub machine_id: &'a str,
}

fn server(row: &Row<'_>) -> rusqlite::Result<Server> {
    Ok(Server {
        id: text(row, "id")?,
        user_id: text(row, "user_id")?,
        slug: text(row, "slug")?,
        display_name: text(row, "display_name")?,
        description: text(row, "description")?,
        transport: Transport::parse(&text(row, "transport")?).unwrap_or(Transport::Stdio),
        command: text(row, "command")?,
        args: list(row, "args")?,
        env: map(row, "env")?,
        cwd: text(row, "cwd")?,
        url: text(row, "url")?,
        headers: map(row, "headers")?,
        secret_refs: map(row, "secret_refs")?,
        requires_host_access: flag(row, "requires_host_access")?,
        container_image: text(row, "container_image")?,
        allow_hosts: list(row, "allow_hosts")?,
        allow_ports: list(row, "allow_ports")?,
        read_mounts: list(row, "read_mounts")?,
        write_mounts: list(row, "write_mounts")?,
        definition_hash: text(row, "definition_hash")?,
        last_probe_error: text(row, "last_probe_error")?,
        auth: ServerAuth::parse(&text(row, "auth")?).unwrap_or(ServerAuth::None),
        deleted_at: maybe(row, "deleted_at")?,
    })
}

fn tool(row: &Row<'_>) -> rusqlite::Result<Tool> {
    Ok(Tool {
        id: text(row, "id")?,
        server_id: text(row, "server_id")?,
        name: text(row, "name")?,
        exposed_name: text(row, "exposed_name")?,
        title: text(row, "title")?,
        description: text(row, "description")?,
        input_schema: map(row, "input_schema")?,
        definition_hash: text(row, "definition_hash")?,
        quarantined: flag(row, "quarantined")?,
        quarantine_reason: text(row, "quarantine_reason")?,
    })
}

fn skill(row: &Row<'_>) -> rusqlite::Result<Skill> {
    Ok(Skill {
        id: text(row, "id")?,
        user_id: text(row, "user_id")?,
        slug: text(row, "slug")?,
        display_name: text(row, "display_name")?,
        description: text(row, "description")?,
        body: text(row, "body")?,
        version: row.get("version")?,
        content_hash: text(row, "content_hash")?,
        source: SkillSource::parse(&text(row, "source")?).unwrap_or(SkillSource::Hub),
        source_path: text(row, "source_path")?,
        source_ref: text(row, "source_ref")?,
        deleted_at: maybe(row, "deleted_at")?,
    })
}

const LIVE: &str = "deleted_at IS NULL";
const DELETED: &str = "deleted_at IS NOT NULL";

impl Sql<'_> {
    pub fn server(&self, id: &str) -> Result<Option<Server>> {
        let query = format!("SELECT * FROM mcp_servers WHERE id = ? AND {LIVE}");
        self.one(&query, [id], server)
    }

    /// One that can still be restored.
    pub fn deleted_server(&self, id: &str) -> Result<Option<Server>> {
        let query = format!("SELECT * FROM mcp_servers WHERE id = ? AND {DELETED}");
        self.one(&query, [id], server)
    }

    pub fn server_by_slug(&self, user: &str, slug: &str) -> Result<Option<Server>> {
        let query = format!("SELECT * FROM mcp_servers WHERE user_id = ? AND slug = ? AND {LIVE}");
        self.one(&query, [user, slug], server)
    }

    /// The names given to the tools and the hash of a snapshot depend on this order, which is the
    /// one of the bytes.
    pub fn servers_of_user(&self, user: &str) -> Result<Vec<Server>> {
        let query =
            format!("SELECT * FROM mcp_servers WHERE user_id = ? AND {LIVE} ORDER BY slug, id");
        self.all(&query, [user], server)
    }

    pub fn all_servers(&self) -> Result<Vec<Server>> {
        let query = format!("SELECT * FROM mcp_servers WHERE {LIVE} ORDER BY user_id, slug, id");
        self.all(&query, [], server)
    }

    pub fn insert_server(&self, new: NewServer<'_>) -> Result<String> {
        // The slug of a deleted one is free, and what was left of it goes now.
        let query =
            format!("SELECT id FROM mcp_servers WHERE user_id = ? AND slug = ? AND {DELETED}");
        if let Some(id) = self.one(&query, [new.user_id, new.slug], |row| text(row, "id"))? {
            self.purge_server(&id)?;
        }
        let mut fields: Fields = vec![
            ("user_id", new.user_id.to_owned().into()),
            ("slug", new.slug.to_owned().into()),
        ];
        fields.extend(new.fields);
        self.insert("mcp_servers", fields)
    }

    pub fn update_server(&self, id: &str, fields: Fields) -> Result<()> {
        self.update("mcp_servers", id, fields)
    }

    /// Out of the catalog and of the snapshots, with its tools, its rules and its account kept
    /// until the purge.
    pub fn delete_server(&self, id: &str) -> Result<()> {
        self.update("mcp_servers", id, vec![("deleted_at", now_iso().into())])
    }

    pub fn restore_server(&self, id: &str) -> Result<()> {
        self.update("mcp_servers", id, vec![("deleted_at", Value::Null)])
    }

    fn purge_server(&self, id: &str) -> Result<()> {
        self.run(
            "DELETE FROM exposure_rules WHERE resource_type = 'mcp_tool' \
             AND resource_id IN (SELECT id FROM mcp_tools WHERE server_id = ?)",
            [id],
        )?;
        self.forget_resource("mcp_server", id)?;
        self.run("DELETE FROM mcp_servers WHERE id = ?", [id])?;
        self.purged.borrow_mut().push(id.to_owned());
        Ok(())
    }

    pub fn tools_of_server(&self, server: &str) -> Result<Vec<Tool>> {
        let query = "SELECT * FROM mcp_tools WHERE server_id = ? ORDER BY name, id";
        self.all(query, [server], tool)
    }

    pub fn tool(&self, id: &str) -> Result<Option<Tool>> {
        self.one("SELECT * FROM mcp_tools WHERE id = ?", [id], tool)
    }

    /// Names already given to the tools of the other servers of the person, deleted ones included.
    pub fn taken_names(&self, user: &str, except: &str) -> Result<HashSet<String>> {
        let query = "SELECT t.exposed_name FROM mcp_tools t JOIN mcp_servers s ON s.id = \
                     t.server_id WHERE s.user_id = ? AND t.server_id != ? AND t.exposed_name != ''";
        let names = self.all(query, [user, except], |row| text(row, "exposed_name"))?;
        Ok(names.into_iter().collect())
    }

    pub fn insert_tool(&self, server: &str, name: &str, fields: Fields) -> Result<()> {
        let mut row: Fields = vec![
            ("server_id", server.to_owned().into()),
            ("name", name.to_owned().into()),
        ];
        row.extend(fields);
        self.insert("mcp_tools", row).map(drop)
    }

    pub fn update_tool(&self, id: &str, fields: Fields) -> Result<()> {
        self.update("mcp_tools", id, fields)
    }

    pub fn skill(&self, id: &str) -> Result<Option<Skill>> {
        let query = format!("SELECT * FROM skills WHERE id = ? AND {LIVE}");
        self.one(&query, [id], skill)
    }

    pub fn deleted_skill(&self, id: &str) -> Result<Option<Skill>> {
        let query = format!("SELECT * FROM skills WHERE id = ? AND {DELETED}");
        self.one(&query, [id], skill)
    }

    pub fn skill_by_slug(&self, user: &str, slug: &str) -> Result<Option<Skill>> {
        let query = format!("SELECT * FROM skills WHERE user_id = ? AND slug = ? AND {LIVE}");
        self.one(&query, [user, slug], skill)
    }

    pub fn deleted_skill_by_slug(&self, user: &str, slug: &str) -> Result<Option<Skill>> {
        let query = format!("SELECT * FROM skills WHERE user_id = ? AND slug = ? AND {DELETED}");
        self.one(&query, [user, slug], skill)
    }

    pub fn skills_of_user(&self, user: &str) -> Result<Vec<Skill>> {
        let query = format!("SELECT * FROM skills WHERE user_id = ? AND {LIVE} ORDER BY slug, id");
        self.all(&query, [user], skill)
    }

    pub fn external_skills_of_machine(&self, user: &str, machine: &str) -> Result<Vec<Skill>> {
        let query = format!(
            "SELECT * FROM skills WHERE user_id = ? AND source = 'external' \
             AND source_machine_id = ? AND {LIVE} ORDER BY slug"
        );
        self.all(&query, [user, machine], skill)
    }

    pub fn insert_skill(&self, new: NewSkill<'_>) -> Result<String> {
        if let Some(previous) = self.deleted_skill_by_slug(new.user_id, new.slug)? {
            self.purge_skill(&previous.id)?;
        }
        let mut fields: Fields = vec![
            ("user_id", new.user_id.to_owned().into()),
            ("slug", new.slug.to_owned().into()),
            ("display_name", new.display_name.to_owned().into()),
            ("description", new.description.to_owned().into()),
            ("body", new.body.to_owned().into()),
            ("content_hash", new.content_hash.to_owned().into()),
        ];
        if let Some(external) = new.external {
            fields.extend([
                ("source", SkillSource::External.as_str().to_owned().into()),
                ("source_path", external.path.to_owned().into()),
                ("source_ref", external.reference.to_owned().into()),
                ("source_machine_id", external.machine_id.to_owned().into()),
            ]);
        }
        self.insert("skills", fields)
    }

    pub fn update_skill(&self, id: &str, fields: Fields) -> Result<()> {
        self.update("skills", id, fields)
    }

    pub fn delete_skill(&self, id: &str) -> Result<()> {
        self.update("skills", id, vec![("deleted_at", now_iso().into())])
    }

    pub fn restore_skill(&self, id: &str) -> Result<()> {
        self.update("skills", id, vec![("deleted_at", Value::Null)])
    }

    pub fn purge_skill(&self, id: &str) -> Result<()> {
        self.forget_resource("skill", id)?;
        self.run("DELETE FROM skills WHERE id = ?", [id])?;
        Ok(())
    }

    /// Removes for good what was deleted before `before`; the result is how many servers and skills.
    pub fn purge_deleted(&self, before: &str) -> Result<(usize, usize)> {
        let old = |table: &str| {
            let query = format!("SELECT id FROM {table} WHERE {DELETED} AND deleted_at < ?");
            self.all(&query, [before], |row| text(row, "id"))
        };
        let (servers, skills) = (old("mcp_servers")?, old("skills")?);
        for id in &servers {
            self.purge_server(id)?;
        }
        for id in &skills {
            self.purge_skill(id)?;
        }
        Ok((servers.len(), skills.len()))
    }
}

/// A list or a map, as the column that holds it wants it.
pub fn column(name: &'static str, value: &JsValue) -> (&'static str, Value) {
    (name, stored(value))
}
