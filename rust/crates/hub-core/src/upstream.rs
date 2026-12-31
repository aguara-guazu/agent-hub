//! The tools of the catalog that the hub calls on its own.

use std::sync::Arc;

use hub_contracts::ContractError;
use hub_contracts::core::{ResourceType, RuleState, ServerAuth};
use hub_gateway::runtime::{
    CallResult, CallTrace, ConnectionPool, PoolCallRecord, PoolOptions, UpstreamError,
    default_runtimes,
};
use hub_gateway::secrets::SecretResolver;
use hub_gateway::spec::UpstreamSpec;
use hub_js::JsValue;
use hub_mcp::oauth::OAuthStore;
use hub_memory::data::string;
use hub_memory::error::Result;

use crate::catalog::probe;
use crate::policy::Snapshot;
use crate::store::{NewToolCall, Sql, Store};

/// Who calls when it is the person, from the interface.
const PERSON: &str = "memory-ui";

/// A server that can be used now, with the names of the tools that are on.
pub struct Usable {
    pub id: String,
    pub tools: Vec<String>,
    pub oauth: bool,
    spec: UpstreamSpec,
}

impl Usable {
    pub fn slug(&self) -> &str {
        &self.spec.slug
    }

    pub fn has(&self, tool: &str) -> bool {
        self.tools.iter().any(|name| name == tool)
    }
}

pub struct Upstream {
    store: Store,
    owner: String,
    accounts: OAuthStore,
    pool: ConnectionPool,
}

/// The gateways report the calls of the clients. These have no other trail.
fn record(store: &Store, owner: &str, call: PoolCallRecord) -> Result<()> {
    store.work(|sql| {
        let Some(owner) = sql.user(owner)? else {
            return Ok(());
        };
        let person = call.agent_id.starts_with(&format!("{PERSON}:"));
        let agent = match person {
            true => None,
            false => sql.agent(&call.agent_id)?,
        };
        let principal = match &agent {
            Some(agent) => agent.cli_kind.as_str().to_owned(),
            None if person => PERSON.to_owned(),
            None => call.agent_id,
        };
        let error = match call.error.is_empty() && call.is_error {
            true => "tool_error".to_owned(),
            false => call.error,
        };
        sql.insert_tool_call(NewToolCall {
            organization_id: owner.organization_id,
            agent_instance_id: agent.map(|agent| agent.id),
            user_id: Some(owner.id),
            server_slug: call.server_slug,
            tool_name: call.tool_name,
            exposed_name: String::new(),
            decision: "allow".to_owned(),
            denial_reason: String::new(),
            args_digest: call.args_digest,
            duration_ms: call.duration_ms as f64,
            error,
            principal: Some(principal),
            run_id: call.trace.run_id,
            intent_id: call.trace.intent_id,
            call_id: call.trace.call_id,
        })
    })
}

/// What `agent` sees: the rules of the person, its own, and what its state takes away.
fn of_agent(sql: &Sql<'_>, owner: &str, agent: &str) -> Result<Vec<Usable>> {
    let refused = || ContractError::new(403, "La sesión no pertenece al dueño de esta memoria");
    let agent = sql.agent(agent)?.ok_or_else(refused)?;
    let machine = sql.machine(&agent.machine_id)?;
    if machine.is_none_or(|machine| machine.user_id != owner) {
        return Err(refused().into());
    }
    let snapshot = Snapshot::of(sql, agent)?.body;
    let entries = |value: Option<&JsValue>| match value {
        Some(JsValue::Array(entries)) => entries.clone(),
        _ => Vec::new(),
    };
    let servers = entries(snapshot.get("servers")).into_iter().map(|server| {
        let tools = entries(server.get("tools")).into_iter();
        Usable {
            id: string(server.get("id")).unwrap_or_default(),
            tools: tools.filter_map(|tool| string(tool.get("name"))).collect(),
            oauth: string(server.get("auth")).as_deref() == Some(ServerAuth::Oauth.as_str()),
            spec: UpstreamSpec::from_snapshot(&server.to_serde()),
        }
    });
    Ok(servers.collect())
}

fn of_person(sql: &Sql<'_>, owner: &str) -> Result<Vec<Usable>> {
    let on = |kind: ResourceType, id: &str| -> Result<bool> {
        let rule = sql.rule(owner, None, kind, id)?;
        Ok(rule.is_none_or(|rule| rule.state != RuleState::Off))
    };
    let mut servers = Vec::new();
    for server in sql.servers_of_user(owner)? {
        if !on(ResourceType::McpServer, &server.id)? {
            continue;
        }
        let mut tools = Vec::new();
        for tool in sql.tools_of_server(&server.id)? {
            if !tool.quarantined && on(ResourceType::McpTool, &tool.id)? {
                tools.push(tool.name);
            }
        }
        servers.push(Usable {
            tools,
            oauth: server.auth == ServerAuth::Oauth,
            spec: probe::spec(&server),
            id: server.id,
        });
    }
    Ok(servers)
}

impl Upstream {
    pub fn new(
        store: &Store,
        owner: &str,
        accounts: &OAuthStore,
        secrets: &Arc<SecretResolver>,
    ) -> Self {
        let (audited, person) = (store.clone(), owner.to_owned());
        let options = PoolOptions {
            on_call: Some(Box::new(move |call| {
                // The call was already made: what happens with its trail does not change it.
                let _ = record(&audited, &person, call);
                Box::pin(async {})
            })),
            ..PoolOptions::default()
        };
        Self {
            store: store.clone(),
            owner: owner.to_owned(),
            accounts: accounts.clone(),
            pool: ConnectionPool::new(
                default_runtimes(secrets.clone(), Some(accounts.clone())),
                options,
            ),
        }
    }

    /// What `agent` may use now, or the person without one.
    pub fn servers(&self, agent: Option<&str>) -> Result<Vec<Usable>> {
        self.store.work(|sql| match agent {
            Some(agent) => of_agent(sql, &self.owner, agent),
            None => of_person(sql, &self.owner),
        })
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn switches(&self) -> &Store {
        &self.store
    }

    /// Whether the person already gave access to `server`, when it asks for it.
    pub fn is_open(&self, server: &Usable) -> bool {
        !server.oauth || self.accounts.has_tokens(&server.id).unwrap_or(false)
    }

    pub async fn call(
        &self,
        agent: Option<&str>,
        server: &Usable,
        tool: &str,
        arguments: JsValue,
    ) -> Result<CallResult, UpstreamError> {
        let trace = CallTrace::default();
        self.call_traced(agent, server, tool, arguments, trace)
            .await
    }

    /// [`Self::call`] with what ties the call to the run and the intent that asked for it.
    pub async fn call_traced(
        &self,
        agent: Option<&str>,
        server: &Usable,
        tool: &str,
        arguments: JsValue,
        trace: CallTrace,
    ) -> Result<CallResult, UpstreamError> {
        let who = agent.map_or_else(|| format!("{PERSON}:{}", self.owner), str::to_owned);
        let call = self
            .pool
            .call_tool(&who, &server.spec, tool, arguments, None, trace);
        call.await
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}
