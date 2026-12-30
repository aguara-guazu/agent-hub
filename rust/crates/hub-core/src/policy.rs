//! What each client sees of the catalog of its person. No other place decides it.
//!
//! A resource is on until a rule of the person turns it off, and the rule of the client prevails
//! over that one. Tools follow their server. What a module, the state of the client, a quarantine
//! or a run profile takes away no rule gives back.

use std::collections::{HashMap, HashSet};

use hub_contracts::ContractError;
use hub_contracts::collaboration::is_collaboration_tool;
use hub_contracts::core::{ResourceType, RuleState, SkillSource, now_iso};
use hub_contracts::modules::{MODULES, ModuleId, operation_modules};
use hub_contracts::run_profiles::{
    ProfileEndpoint, ProfileToolRef, RUN_PROFILE_DENIAL, RunProfileKind, profile_allows_tool,
};
use hub_js::{JsValue, sort_compare};
use hub_memory::data::{Data, hash, js, object};
use hub_memory::error::Result;

use crate::naming::exposed_name;
use crate::store::{
    Agent, COLLABORATION, MEMORY_SERVER, Machine, PRIORITY, Rule, Server, Skill, Sql, Tool, User,
};

#[derive(Clone, Debug)]
pub struct Decision {
    pub exposed: bool,
    /// What decided: `default_on`, `user`, `client` or a gate.
    pub source: &'static str,
    pub detail: String,
}

impl Decision {
    fn on(source: &'static str, detail: impl Into<String>) -> Self {
        Self {
            exposed: true,
            source,
            detail: detail.into(),
        }
    }

    pub fn off(source: &'static str, detail: impl Into<String>) -> Self {
        Self {
            exposed: false,
            source,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Resource<'a> {
    Server(&'a Server),
    Tool(&'a Server, &'a Tool),
    Skill(&'a Skill),
}

impl Resource<'_> {
    pub fn kind(self) -> ResourceType {
        match self {
            Self::Server(_) => ResourceType::McpServer,
            Self::Tool(..) => ResourceType::McpTool,
            Self::Skill(_) => ResourceType::Skill,
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Server(server) => &server.id,
            Self::Tool(_, tool) => &tool.id,
            Self::Skill(skill) => &skill.id,
        }
    }

    pub fn slug(self) -> String {
        match self {
            Self::Server(server) => server.slug.clone(),
            Self::Tool(server, tool) => format!("{}/{}", server.slug, tool.name),
            Self::Skill(skill) => skill.slug.clone(),
        }
    }
}

type Rules = HashMap<(String, String), Rule>;

fn by_resource(rules: Vec<Rule>) -> Rules {
    let entry = |rule: Rule| ((rule.resource_type.clone(), rule.resource_id.clone()), rule);
    rules.into_iter().map(entry).collect()
}

fn state(rules: &Rules, resource: Resource<'_>) -> Option<RuleState> {
    rule(rules, resource).map(|rule| rule.state)
}

fn rule<'a>(rules: &'a Rules, resource: Resource<'_>) -> Option<&'a Rule> {
    let kind = resource.kind().as_str().to_owned();
    rules.get(&(kind, resource.id().to_owned()))
}

/// What every client of a person has in common: the catalog and the rules of the person.
pub struct Shared {
    pub user: User,
    pub servers: Vec<(Server, Vec<Tool>)>,
    pub skills: Vec<Skill>,
    rules: Rules,
    off: Vec<ModuleId>,
    collaboration: bool,
    priority: bool,
    memory_server: Option<String>,
}

impl Shared {
    pub fn load(sql: &Sql<'_>, user: User) -> Result<Self> {
        let servers = sql.servers_of_user(&user.id)?;
        let skills = sql.skills_of_user(&user.id)?;
        Self::with(sql, user, servers, skills)
    }

    fn with(sql: &Sql<'_>, user: User, servers: Vec<Server>, skills: Vec<Skill>) -> Result<Self> {
        let with_tools = |server: Server| {
            let tools = sql.tools_of_server(&server.id)?;
            Ok((server, tools))
        };
        let modules = MODULES.iter().map(|module| module.id);
        Ok(Self {
            servers: servers.into_iter().map(with_tools).collect::<Result<_>>()?,
            skills,
            rules: by_resource(sql.user_rules(&user.id)?),
            off: modules.filter(|module| !sql.module(*module)).collect(),
            collaboration: sql.on(COLLABORATION) && sql.module(ModuleId::Agents),
            priority: sql.on(PRIORITY),
            memory_server: sql.setting(MEMORY_SERVER),
            user,
        })
    }

    pub fn user_rule(&self, resource: Resource<'_>) -> Option<RuleState> {
        state(&self.rules, resource)
    }
}

pub struct Context<'a> {
    pub agent: Agent,
    pub machine: Machine,
    shared: &'a Shared,
    rules: Rules,
}

impl<'a> Context<'a> {
    pub fn load(sql: &Sql<'_>, shared: &'a Shared, agent: Agent, machine: Machine) -> Result<Self> {
        Ok(Self {
            rules: by_resource(sql.client_rules(&agent.id)?),
            agent,
            machine,
            shared,
        })
    }

    pub fn client_rule(&self, resource: Resource<'_>) -> Option<RuleState> {
        state(&self.rules, resource)
    }

    fn is_memory(&self, server: &Server) -> bool {
        self.shared.memory_server.as_deref() == Some(server.id.as_str())
    }

    /// What takes the resource away whatever the rules say.
    fn gate(&self, resource: Resource<'_>) -> Option<Decision> {
        let required = match resource {
            Resource::Skill(_) => vec![ModuleId::Skills],
            Resource::Tool(server, tool) if self.is_memory(server) => {
                let mut required = vec![ModuleId::Mcp];
                required.extend(operation_modules(&tool.name));
                required
            }
            _ => vec![ModuleId::Mcp],
        };
        if let Some(off) = required.iter().find(|id| self.shared.off.contains(id)) {
            let detail = format!("{} está desactivado en Ajustes", off.definition().label);
            return Some(Decision::off("module_disabled", detail));
        }
        let collaborative = match resource {
            Resource::Server(_) => false,
            Resource::Tool(_, tool) => is_collaboration_tool(&tool.name),
            Resource::Skill(skill) => {
                ["local-collaboration", "hub-collaboration"].contains(&skill.slug.as_str())
            }
        };
        if collaborative && !self.shared.collaboration {
            let detail = "La colaboración está desactivada en Ajustes";
            return Some(Decision::off("collaboration_disabled", detail));
        }
        (!self.agent.enabled)
            .then(|| Decision::off("client_disabled", "Este cliente está pausado en el hub"))
    }

    /// The decision without looking at the server of a tool nor at its quarantine.
    fn own(&self, resource: Resource<'_>) -> Decision {
        if let Some(decision) = self.gate(resource) {
            return decision;
        }
        let mut decision = match resource {
            Resource::Tool(server, _) => Decision::on(
                "inherited_from_server",
                format!("heredado de {}", server.slug),
            ),
            _ => Decision::on("default_on", "es tuyo y no lo apagaste en ningun nivel"),
        };
        let levels = [
            (
                &self.shared.rules,
                "user",
                "regla tuya para todos los clientes",
            ),
            (&self.rules, "client", "regla de este cliente"),
        ];
        for (rules, source, detail) in levels {
            let rule = rule(rules, resource).filter(|rule| rule.state != RuleState::Inherit);
            if let Some(rule) = rule {
                let reason = (!rule.reason.is_empty()).then(|| rule.reason.clone());
                decision = Decision {
                    exposed: rule.state == RuleState::On,
                    source,
                    detail: reason.unwrap_or_else(|| detail.to_owned()),
                };
            }
        }
        decision
    }

    pub fn decide(&self, resource: Resource<'_>) -> Decision {
        let Resource::Tool(server, tool) = resource else {
            return self.own(resource);
        };
        if tool.quarantined {
            return Decision::off("quarantine", quarantine(tool));
        }
        let parent = self.own(Resource::Server(server));
        if !parent.exposed {
            let slug = &server.slug;
            let detail = format!("el server {slug} no esta expuesto: {}", parent.detail);
            return Decision::off("server_off", detail);
        }
        self.own(resource)
    }

    /// Also with what the profile of a run leaves out.
    fn offers(&self, server: &Server, tool: &Tool) -> bool {
        let profile = RunProfileKind::parse(&self.agent.cli_kind);
        self.decide(Resource::Tool(server, tool)).exposed
            && profile.is_none_or(|profile| self.within(profile, server, tool))
    }

    pub fn snapshot(&self) -> Snapshot {
        let profile = RunProfileKind::parse(&self.agent.cli_kind);
        let mut denied = Vec::new();
        let mut deny = |resource: Resource<'_>, decision: Decision| {
            denied.push((
                resource.kind().as_str(),
                resource.slug(),
                denial(resource, decision),
            ));
        };
        let mut taken = HashSet::new();
        let mut servers = Vec::new();
        for (server, all) in &self.shared.servers {
            let decision = self.own(Resource::Server(server));
            if !decision.exposed {
                deny(Resource::Server(server), decision);
                continue;
            }
            let mut tools = Vec::new();
            for tool in all {
                let resource = Resource::Tool(server, tool);
                let mut decision = self.decide(resource);
                let outside = profile.is_some_and(|profile| !self.within(profile, server, tool));
                if decision.exposed && outside {
                    decision = Decision::off("run_profile", RUN_PROFILE_DENIAL);
                }
                if !decision.exposed {
                    deny(resource, decision);
                    continue;
                }
                let mut name = tool.exposed_name.clone();
                if name.is_empty() || taken.contains(&name) {
                    name = exposed_name(&server.slug, &tool.name, &taken);
                }
                tools.push(tool_entry(tool, &name));
                taken.insert(name);
            }
            if profile.is_none() || !tools.is_empty() {
                servers.push(server_entry(server, tools));
            }
        }
        let mut skills = Vec::new();
        for skill in &self.shared.skills {
            let decision = match profile {
                Some(_) => Decision::off("run_profile", RUN_PROFILE_DENIAL),
                None => self.own(Resource::Skill(skill)),
            };
            if decision.exposed {
                skills.push(skill_entry(skill));
            } else {
                deny(Resource::Skill(skill), decision);
            }
        }
        denied.sort_by(|a, b| a.0.cmp(b.0).then_with(|| sort_compare(&a.1, &b.1)));
        let denied = denied.into_iter().map(|(_, _, entry)| entry).collect();
        let body = object([
            ("agent_instance_id", js(self.agent.id.as_str())),
            ("cli_kind", js(self.agent.cli_kind.as_str())),
            ("user_id", js(self.shared.user.id.as_str())),
            ("user_email", js(self.shared.user.email.as_str())),
            ("machine_id", js(self.machine.id.as_str())),
            ("agent_hub_priority", js(self.shared.priority)),
            ("servers", JsValue::Array(servers)),
            ("skills", JsValue::Array(skills)),
            ("denied", JsValue::Array(denied)),
        ]);
        Snapshot {
            hash: hash(&body),
            body,
        }
    }

    fn within(&self, profile: RunProfileKind, server: &Server, tool: &Tool) -> bool {
        let endpoint = ProfileEndpoint {
            transport: server.transport.as_str(),
            url: &server.url,
        };
        let reference = ProfileToolRef {
            memory: self.is_memory(server),
            tool: &tool.name,
            endpoint: Some(endpoint),
        };
        profile_allows_tool(profile, reference)
    }
}

/// Whether a client has all of `tools` of the memory, without looking at the rest of the catalog.
pub fn has_memory_tools(sql: &Sql<'_>, agent: Agent, tools: &[&str]) -> Result<bool> {
    let server = match sql.setting(MEMORY_SERVER) {
        Some(id) => sql.server(&id)?,
        None => None,
    };
    let (user, machine) = owner_of(sql, &agent)?;
    let Some(server) = server.filter(|server| server.user_id == user.id) else {
        return Ok(false);
    };
    let shared = Shared::with(sql, user, vec![server], Vec::new())?;
    let context = Context::load(sql, &shared, agent, machine)?;
    let has = |name: &&str| {
        let mut servers = shared.servers.iter();
        servers.any(|(server, tools)| {
            let mut tools = tools.iter();
            tools.any(|tool| tool.name == *name && context.offers(server, tool))
        })
    };
    Ok(tools.iter().all(has))
}

fn owner_of(sql: &Sql<'_>, agent: &Agent) -> Result<(User, Machine)> {
    let machine = sql.machine(&agent.machine_id)?;
    let machine = machine.ok_or_else(ContractError::internal)?;
    let user = sql.user(&machine.user_id)?;
    Ok((user.ok_or_else(ContractError::internal)?, machine))
}

pub fn quarantine(tool: &Tool) -> &str {
    match tool.quarantine_reason.as_str() {
        "" => "definicion cambiada, pendiente de revision",
        reason => reason,
    }
}

/// What a client may use. `hash` changes with anything in `body`.
pub struct Snapshot {
    pub hash: String,
    pub body: JsValue,
}

impl Snapshot {
    /// Of a client that exists.
    pub fn of(sql: &Sql<'_>, agent: Agent) -> Result<Self> {
        let (user, machine) = owner_of(sql, &agent)?;
        let shared = Shared::load(sql, user)?;
        Ok(Context::load(sql, &shared, agent, machine)?.snapshot())
    }

    /// What is sent to a client and kept.
    pub fn payload(&self) -> JsValue {
        let mut payload = Data::new(Some(&self.body));
        payload.set("snapshot_hash", self.hash.as_str());
        payload.set("generated_at", now_iso());
        payload.into_value()
    }
}

fn denial(resource: Resource<'_>, decision: Decision) -> JsValue {
    object([
        ("resource_type", js(resource.kind().as_str())),
        ("resource_id", js(resource.id())),
        ("slug", js(resource.slug())),
        ("exposed", js(false)),
        ("source", js(decision.source)),
        ("detail", js(decision.detail)),
    ])
}

fn tool_entry(tool: &Tool, name: &str) -> JsValue {
    let schema = match &tool.input_schema {
        JsValue::Object(entries) if !entries.is_empty() => tool.input_schema.clone(),
        _ => object([
            ("type", js("object")),
            ("properties", JsValue::Object(Vec::new())),
        ]),
    };
    object([
        ("id", js(tool.id.as_str())),
        ("name", js(tool.name.as_str())),
        ("exposed_name", js(name)),
        ("title", js(tool.title.as_str())),
        ("description", js(tool.description.as_str())),
        ("input_schema", schema),
        ("definition_hash", js(tool.definition_hash.as_str())),
    ])
}

fn server_entry(server: &Server, tools: Vec<JsValue>) -> JsValue {
    object([
        ("id", js(server.id.as_str())),
        ("slug", js(server.slug.as_str())),
        ("display_name", js(server.display_name.as_str())),
        ("transport", js(server.transport.as_str())),
        ("command", js(server.command.as_str())),
        ("args", server.args.clone()),
        ("env", server.env.clone()),
        ("cwd", js(server.cwd.as_str())),
        ("url", js(server.url.as_str())),
        ("headers", server.headers.clone()),
        ("secret_refs", server.secret_refs.clone()),
        ("auth", js(server.auth.as_str())),
        ("requires_host_access", js(server.requires_host_access)),
        ("container_image", js(server.container_image.as_str())),
        ("allow_hosts", server.allow_hosts.clone()),
        ("allow_ports", server.allow_ports.clone()),
        ("read_mounts", server.read_mounts.clone()),
        ("write_mounts", server.write_mounts.clone()),
        ("tools", JsValue::Array(tools)),
    ])
}

fn skill_entry(skill: &Skill) -> JsValue {
    let mut entry = Data::new(Some(&object([
        ("id", js(skill.id.as_str())),
        ("slug", js(skill.slug.as_str())),
        ("display_name", js(skill.display_name.as_str())),
        ("description", js(skill.description.as_str())),
        ("body", js(skill.body.as_str())),
        ("version", js(skill.version)),
        ("content_hash", js(skill.content_hash.as_str())),
    ])));
    // Only the external ones say where they come from.
    if skill.source == SkillSource::External {
        entry.set("source", skill.source.as_str());
        entry.set("source_path", skill.source_path.as_str());
        entry.set("source_ref", skill.source_ref.as_str());
    }
    entry.into_value()
}
