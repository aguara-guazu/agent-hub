//! What the assistants read through the catalog: the two Notion reads of the contracts, and the Hub
//! tools of a client of this machine that only read.

use hub_contracts::ContractError;
use hub_contracts::core::{ResourceType, RuleState};
use hub_contracts::modules::CONTRACT_TRACKING_MODULES;
use hub_gateway::memory_bridge::resident_read_annotations;
use hub_gateway::runtime::result_text;
use hub_js::{JsValue, parse};
use hub_memory::assistants::notion_reader::{NotionRead, Tool};
use hub_memory::assistants::sessions::ReadTools;
use hub_memory::data::string;
use hub_memory::error::Error;
use hub_memory::{Cancel, Reply, Switches};
use serde_json::Value;

use crate::policy::Snapshot;
use crate::store::{Sql, Store};
use crate::upstream::Upstream;

const PAUSED: &str = "La lectura de contratos de Notion está pausada";
const NOT_CONNECTED: &str =
    "Conectá la cuenta de Notion en Servidores MCP para verificar los contratos";
const UNREAD: &str =
    "Notion no pudo verificar los contratos. Revisá el acceso a la base y sus relaciones.";
const NOT_JSON: &str = "Notion devolvió una respuesta que no se pudo leer";
const ABORTED: &str = "This operation was aborted";

fn refused<T>(status: u16, message: impl Into<String>) -> Result<T, Error> {
    Err(ContractError::new(status, message).into())
}

impl Upstream {
    /// The id of the Notion server, when the person has it on and signed in.
    fn notion_server(&self) -> Result<Option<String>, Error> {
        let server = self.switches().work(|sql| {
            let Some(server) = sql.server_by_slug(self.owner(), "notion")? else {
                return Ok(None);
            };
            let rule = sql.rule(self.owner(), None, ResourceType::McpServer, &server.id)?;
            let on = rule.is_none_or(|rule| rule.state != RuleState::Off);
            Ok::<_, Error>(on.then_some(server.id))
        })?;
        Ok(server)
    }

    async fn notion(&self, tool: Tool, arguments: &Value, cancel: &Cancel) -> Result<Value, Error> {
        if cancel.is_cancelled() {
            return refused(500, ABORTED);
        }
        let switches = self.switches();
        if !CONTRACT_TRACKING_MODULES
            .into_iter()
            .all(|module| switches.enabled(module))
        {
            return refused(409, PAUSED);
        }
        let name = match tool {
            Tool::Fetch => "notion-fetch",
            Tool::Query => "notion-query-data-sources",
        };
        let id = self.notion_server()?;
        let server = self.servers(None)?.into_iter();
        let server = server
            .filter(|server| Some(&server.id) == id.as_ref())
            .find(|server| self.is_open(server));
        let Some(server) = server else {
            return refused(409, NOT_CONNECTED);
        };
        let found = server
            .tools
            .iter()
            .find(|known| known.replace('_', "-") == name);
        let Some(found) = found else {
            return refused(
                403,
                format!("Habilitá la lectura {name} del servidor Notion"),
            );
        };
        let arguments = JsValue::from(arguments);
        let result = match self.call(None, &server, found, arguments).await {
            Ok(result) => result,
            Err(error) => return refused(500, error.to_string()),
        };
        if cancel.is_cancelled() {
            return refused(500, ABORTED);
        }
        if result.is_error {
            return refused(502, UNREAD);
        }
        if let Some(data) = &result.structured_content
            && (data.get("results").is_some() || data.get("text").is_some())
        {
            return Ok(data.to_serde());
        }
        match parse(&result_text(&result)) {
            Ok(data) => Ok(data.to_serde()),
            Err(_) => refused(502, NOT_JSON),
        }
    }
}

impl NotionRead for Upstream {
    fn read<'a>(
        &'a self,
        tool: Tool,
        args: &'a Value,
        cancel: &'a Cancel,
    ) -> Reply<'a, Value, Error> {
        Box::pin(self.notion(tool, args, cancel))
    }
}

/// The read-only Hub tools offered to the first enabled client of a provider in this machine.
pub struct AssistantReadTools {
    pub store: Store,
    pub owner: String,
    pub hostname: String,
    /// The address of this hub, the only one whose memory reads count.
    pub base_url: String,
}

fn entries(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(entries)) => entries,
        _ => &[],
    }
}

impl AssistantReadTools {
    fn offered(&self, sql: &Sql<'_>, provider: &str) -> Result<Vec<String>, Error> {
        let clients = sql.agents_of_user(&self.owner)?.into_iter();
        let mut clients = clients.filter(|(agent, machine)| {
            agent.enabled
                && agent.cli_kind.as_str() == provider
                && machine.hostname == self.hostname
        });
        let Some((agent, _)) = clients.next() else {
            return Ok(Vec::new());
        };
        let snapshot = Snapshot::of(sql, agent)?.body;
        let mut names = Vec::new();
        for server in entries(snapshot.get("servers")) {
            let text = |value: &JsValue, key: &str| string(value.get(key)).unwrap_or_default();
            let (transport, url) = (text(server, "transport"), text(server, "url"));
            for tool in entries(server.get("tools")) {
                let name = text(tool, "name");
                let hub = Some(self.base_url.as_str());
                let reads = resident_read_annotations(&transport, &url, &name, hub);
                if reads.is_some() {
                    names.push(text(tool, "exposed_name"));
                }
            }
        }
        Ok(names)
    }
}

impl ReadTools for AssistantReadTools {
    fn of(&self, provider: &str) -> Vec<String> {
        if !self.store.enabled(hub_contracts::modules::ModuleId::Mcp) {
            return Vec::new();
        }
        // Without the catalog a turn carries no tools of the Hub.
        let found = self.store.work(|sql| self.offered(sql, provider));
        found.unwrap_or_default()
    }
}
