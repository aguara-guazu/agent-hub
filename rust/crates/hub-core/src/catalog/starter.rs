//! The public servers every hub starts with: of the provider itself, that either register the
//! client on their own or need no account.

use hub_contracts::core::{ServerAuth, Transport};
use hub_memory::error::Result;

use crate::input::integer;
use crate::store::{NewServer, Sql};

const VERSION: i64 = 2;
const APPLIED: &str = "starter_catalog_version";

pub struct Starter {
    pub slug: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub url: &'static str,
    pub auth: ServerAuth,
    /// Version of the catalog that brought it.
    since: i64,
}

pub const SERVERS: [Starter; 10] = [
    Starter {
        slug: "atlassian-rovo",
        name: "Atlassian Rovo",
        description: "MCP remoto de Atlassian (Jira y Confluence). Requiere autorizar la cuenta.",
        url: "https://mcp.atlassian.com/v1/mcp/authv2",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "notion",
        name: "Notion",
        description: "MCP remoto de Notion. Requiere autorizar la cuenta.",
        url: "https://mcp.notion.com/mcp",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "supabase",
        name: "Supabase",
        description: "MCP remoto de Supabase. Requiere autorizar la cuenta.",
        url: "https://mcp.supabase.com/mcp",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "cloudflare-developer-platform",
        name: "Cloudflare Developer Platform",
        description: "MCP remoto de Cloudflare. Requiere autorizar la cuenta.",
        url: "https://bindings.mcp.cloudflare.com/mcp",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "datadog",
        name: "Datadog",
        description: "MCP remoto de Datadog (endpoint en vista previa del proveedor). Requiere autorizar la cuenta.",
        url: "https://mcp.datadoghq.com/api/unstable/mcp-server/mcp",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "canva",
        name: "Canva",
        description: "MCP remoto de Canva. Requiere autorizar la cuenta.",
        url: "https://mcp.canva.com/mcp",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "port-io",
        name: "Port IO",
        description: "MCP remoto de Port. Requiere autorizar la cuenta.",
        url: "https://mcp.port.io/v1",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "tactiq",
        name: "Tactiq",
        description: "MCP remoto de Tactiq. Requiere autorizar la cuenta.",
        url: "https://mcp.tactiq.io",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "diio",
        name: "diio",
        description: "MCP remoto de diio. Requiere autorizar la cuenta.",
        url: "https://login.diio.com/mcp/external/handle_server",
        auth: ServerAuth::Oauth,
        since: 1,
    },
    Starter {
        slug: "aws-knowledge",
        name: "AWS Knowledge",
        description: "MCP remoto oficial de AWS: documentación actualizada, referencias de API, novedades y blogs, guía Well-Architected, resolución de problemas, referencias de CDK y CloudFormation, disponibilidad regional de servicios y APIs, y skills de agente de AWS. No requiere cuenta de AWS ni autorización; sujeto a límites de uso.",
        url: "https://knowledge-mcp.global.api.aws",
        auth: ServerAuth::None,
        since: 2,
    },
];

/// Adds what is newer than the last catalog applied, so that a server the person deleted does not
/// come back. The result is what was added.
pub fn apply(sql: &Sql<'_>, owner: &str) -> Result<Vec<&'static str>> {
    let applied = sql.setting(APPLIED).and_then(|text| integer(&text));
    let applied = applied.unwrap_or(0);
    let mut added = Vec::new();
    if applied >= VERSION {
        return Ok(added);
    }
    for server in SERVERS.iter().filter(|server| server.since > applied) {
        if sql.server_by_slug(owner, server.slug)?.is_some() {
            continue;
        }
        let column = |name, value: &str| (name, value.to_owned().into());
        sql.insert_server(NewServer {
            user_id: owner,
            slug: server.slug,
            fields: vec![
                column("display_name", server.name),
                column("description", server.description),
                column("transport", Transport::Http.as_str()),
                column("url", server.url),
                column("auth", server.auth.as_str()),
            ],
        })?;
        added.push(server.slug);
    }
    sql.set_setting(APPLIED, &VERSION.to_string())?;
    Ok(added)
}
