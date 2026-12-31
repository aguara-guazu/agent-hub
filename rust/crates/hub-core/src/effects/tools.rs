//! The tools of one server of the catalog, as the identity that makes the effects may use them.

use std::sync::Arc;

use hub_contracts::modules::ModuleId;
use hub_contracts::run_profiles::{
    ProfileEndpoint, ProfileToolRef, RUN_PROFILE_VERSION, RunProfileKind, profile_allows_tool,
};
use hub_gateway::policy::args_digest;
use hub_gateway::runtime::{CallResult, CallTrace};
use hub_js::JsValue;
use hub_memory::data::new_id;
use hub_memory::error::Result;
use hub_memory::{Reply, Switches};

use crate::store::{NewAgent, NewToolCall, Sql};
use crate::upstream::{Upstream, Usable};

const IDENTITY: RunProfileKind = RunProfileKind::HubEffects;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolFailure {
    /// The identity may not use the tool on that server; nothing was sent.
    Denied,
    /// The call was made or attempted and there is no answer.
    Failed,
}

pub trait EffectTools: Send + Sync {
    /// Whether the rules of the person and the bound of the identity leave the tool on now.
    fn enabled(&self, name: &str) -> bool;

    fn call<'a>(&'a self, name: &'a str, arguments: JsValue) -> Reply<'a, CallResult, ToolFailure>;
}

/// Where the tools of the effects identity are found.
pub trait EffectServers: Send + Sync {
    /// The servers that publish every one of `tools`, turned on, for the identity now.
    fn candidates(&self, tools: &[&str]) -> Vec<String>;

    fn for_server(&self, server: &str, trace: CallTrace) -> Arc<dyn EffectTools>;

    /// Whether a server the identity admits publishes every one of `tools`, even turned off.
    fn published(&self, tools: &[&str]) -> bool;
}

/// The servers of the catalog of the person.
pub struct Catalog(pub Arc<Upstream>);

impl EffectServers for Catalog {
    fn candidates(&self, tools: &[&str]) -> Vec<String> {
        let servers = seen(&self.0).map(|(_, servers)| servers);
        let servers = servers.unwrap_or_default().into_iter();
        let publishes = |server: &Usable| tools.iter().all(|tool| named(server, tool).is_some());
        servers.filter(publishes).map(|server| server.id).collect()
    }

    fn for_server(&self, server: &str, trace: CallTrace) -> Arc<dyn EffectTools> {
        Arc::new(ServerTools::new(self.0.clone(), server.to_owned(), trace))
    }

    fn published(&self, tools: &[&str]) -> bool {
        let owner = self.0.owner();
        let found = self.0.switches().work(|sql| {
            for server in sql.servers_of_user(owner)? {
                let endpoint = ProfileEndpoint {
                    transport: server.transport.as_str(),
                    url: &server.url,
                };
                let published = sql.tools_of_server(&server.id)?;
                let admitted = |name: &str| {
                    published.iter().any(|tool| {
                        let reference = ProfileToolRef {
                            memory: false,
                            tool: &tool.name,
                            endpoint: Some(endpoint),
                        };
                        !tool.quarantined
                            && profile_allows_tool(IDENTITY, reference)
                            && hub_js::lower(&tool.name) == hub_js::lower(name)
                    })
                };
                if tools.iter().all(|name| admitted(name)) {
                    return Ok(true);
                }
            }
            Ok::<_, hub_memory::error::Error>(false)
        });
        found.unwrap_or(false)
    }
}

/// The tools of one server. What they allow is computed again on each call.
pub struct ServerTools {
    upstream: Arc<Upstream>,
    server: String,
    trace: CallTrace,
}

/// The identity, registered on the first machine of the person when it was not yet.
fn identity(sql: &Sql<'_>, owner: &str) -> Result<Option<String>> {
    if let Some(agent) = sql.run_profile_agent(owner, IDENTITY)? {
        return Ok(Some(agent.id));
    }
    let Some(machine) = sql.machines_of_user(owner)?.into_iter().next() else {
        return Ok(None);
    };
    let version = RUN_PROFILE_VERSION.to_string();
    let agent = sql.insert_agent(NewAgent {
        machine_id: &machine.id,
        cli_kind: IDENTITY.as_str(),
        cli_version: &version,
        config_path: "",
    })?;
    Ok(Some(agent))
}

/// The identity and its servers; none without the connections module or before the person has a
/// machine.
fn seen(upstream: &Upstream) -> Option<(String, Vec<Usable>)> {
    let store = upstream.switches();
    if !store.enabled(ModuleId::Connections) {
        return None;
    }
    let owner = upstream.owner();
    let agent = store.work(|sql| identity(sql, owner)).ok().flatten()?;
    let servers = upstream.servers(Some(&agent)).unwrap_or_default();
    Some((agent, servers))
}

impl ServerTools {
    pub fn new(upstream: Arc<Upstream>, server: String, trace: CallTrace) -> Self {
        Self {
            upstream,
            server,
            trace,
        }
    }

    /// The identity and the server as it sees it.
    fn seen(&self) -> (Option<String>, Option<Usable>) {
        let Some((agent, servers)) = seen(&self.upstream) else {
            return (None, None);
        };
        let server = servers.into_iter().find(|server| server.id == self.server);
        (Some(agent), server)
    }

    /// Leaves the trail of a call that was not allowed.
    fn deny(&self, agent: Option<String>, slug: &str, tool: &str, arguments: &JsValue) {
        let owner = self.upstream.owner();
        let reason = if agent.is_some() {
            "tool_off"
        } else {
            "no_identity"
        };
        let digest = args_digest(Some(arguments));
        // The call is refused whether or not its trail could be written.
        let _: Result<()> = self.upstream.switches().work(|sql| {
            let Some(owner) = sql.user(owner)? else {
                return Ok(());
            };
            sql.insert_tool_call(NewToolCall {
                organization_id: owner.organization_id,
                agent_instance_id: agent,
                user_id: Some(owner.id),
                server_slug: slug.to_owned(),
                tool_name: tool.to_owned(),
                exposed_name: String::new(),
                decision: "deny".to_owned(),
                denial_reason: reason.to_owned(),
                args_digest: digest,
                duration_ms: 0.0,
                error: String::new(),
                principal: Some(IDENTITY.as_str().to_owned()),
                run_id: self.trace.run_id.clone(),
                intent_id: self.trace.intent_id.clone(),
                call_id: self.trace.call_id.clone(),
            })
        });
    }
}

fn named(server: &Usable, name: &str) -> Option<String> {
    let wanted = hub_js::lower(name);
    let mut tools = server.tools.iter();
    tools.find(|tool| hub_js::lower(tool) == wanted).cloned()
}

impl EffectTools for ServerTools {
    fn enabled(&self, name: &str) -> bool {
        self.seen()
            .1
            .is_some_and(|server| named(&server, name).is_some())
    }

    fn call<'a>(&'a self, name: &'a str, arguments: JsValue) -> Reply<'a, CallResult, ToolFailure> {
        Box::pin(async move {
            let (agent, server) = self.seen();
            let tool = server.as_ref().and_then(|server| named(server, name));
            let (Some(agent), Some(server), Some(tool)) = (agent.clone(), &server, tool) else {
                let slug = server
                    .as_ref()
                    .map(|server| server.slug())
                    .unwrap_or_default();
                self.deny(agent, slug, name, &arguments);
                return Err(ToolFailure::Denied);
            };
            let trace = CallTrace {
                call_id: Some(new_id()),
                ..self.trace.clone()
            };
            let call = self
                .upstream
                .call_traced(Some(&agent), server, &tool, arguments, trace);
            call.await.map_err(|_| ToolFailure::Failed)
        })
    }
}
