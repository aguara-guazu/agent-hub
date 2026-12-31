//! Joins the modules and answers, for operations, routes and jobs, whether they may run.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use hub_contracts::collaboration::is_collaboration_tool;
use hub_contracts::modules::{
    Disabled, MODULES, ModuleId, ensure_enabled, ensure_operation, job_modules, operation_modules,
    route_is_exempt, route_modules,
};
use hub_contracts::{ContractError, check};
use hub_js::{JsValue, parse};
use serde_json::Value;

use crate::caller::{AgentContext, MCP_ACTOR};
use crate::context::Switches;
use crate::data::truthy;
use crate::module::{Access, Busy, Call, Module, Operation, Reply, Request, Response, Route};

/// Name, description and input schema of every tool, in the order of 1.0.3.
static TOOLS: LazyLock<Vec<JsValue>> = LazyLock::new(|| match parse(include_str!("tools.json")) {
    Ok(JsValue::Array(tools)) => tools,
    _ => Vec::new(),
});

const NO_IDENTITY: &str =
    "La colaboración por MCP requiere la identidad de agente que agrega el gateway.";

/// Operations that clean up, allowed on what no longer accepts writes.
const CLEANUP: [&str; 2] = ["delete_entity", "unlink_entities"];
/// They record the session with their own effects. Those of the schedules do not record it.
const OWN_SESSION: [&str; 3] = ["context", "write_note", "finish_notes"];

/// What the registry asks of the stored projects before a call.
pub trait Records: Send + Sync {
    /// Takes the arguments of the scope out of `call.raw`, resolves [`crate::Scope`] and refuses
    /// what the caller may not see.
    fn read_scope(&self, call: Call) -> Reply<'_, Call>;
    /// Refuses a write on an archived or merged entity.
    fn writable<'a>(&'a self, raw: Option<&'a JsValue>) -> Reply<'a, ()>;
    fn touch_session<'a>(&'a self, agent: &'a AgentContext) -> Reply<'a, ()>;
}

/// The credentials the server knows.
pub trait Doors: Send + Sync {
    /// Id of the person.
    fn session<'a>(&'a self, request: &'a Request) -> Reply<'a, String>;
    fn update<'a>(&'a self, request: &'a Request) -> Reply<'a, ()>;
    /// Whether it is the person or one of its computers.
    fn known<'a>(&'a self, request: &'a Request) -> Reply<'a, ()> {
        Box::pin(async move { self.session(request).await.map(drop) })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteId(usize);

struct Mounted {
    module: usize,
    route: &'static Route,
    required: Vec<ModuleId>,
}

pub struct Registry {
    modules: Vec<Arc<dyn Module>>,
    operations: HashMap<&'static str, (usize, Operation)>,
    routes: Vec<Mounted>,
    jobs: HashMap<&'static str, usize>,
    records: Arc<dyn Records>,
    switches: Arc<dyn Switches>,
    wake_jobs: Box<dyn Fn() + Send + Sync>,
    /// Switches move one at a time, and every module reads the final state.
    transition: tokio::sync::Mutex<()>,
}

impl Registry {
    /// `modules` in the order in which a change of the switches reaches them. An error names what is
    /// declared twice or is not a tool.
    pub fn new(
        modules: Vec<Arc<dyn Module>>,
        records: Arc<dyn Records>,
        switches: Arc<dyn Switches>,
        wake_jobs: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let (mut operations, mut jobs) = (HashMap::new(), HashMap::new());
        let mut routes: Vec<Mounted> = Vec::new();
        for (index, module) in modules.iter().enumerate() {
            for operation in module.operations() {
                if tool(operation.name).is_none() {
                    return Err(format!("{} is not in tools.json", operation.name));
                }
                if operations
                    .insert(operation.name, (index, *operation))
                    .is_some()
                {
                    return Err(format!("operation {} declared twice", operation.name));
                }
            }
            for kind in module.jobs() {
                if jobs.insert(*kind, index).is_some() {
                    return Err(format!("job {kind} declared twice"));
                }
            }
            for route in module.routes() {
                let same = |other: &Mounted| {
                    (other.route.method, other.route.path) == (route.method, route.path)
                };
                if routes.iter().any(same) {
                    return Err(format!(
                        "route {} {} declared twice",
                        route.method, route.path
                    ));
                }
                routes.push(Mounted {
                    module: index,
                    route,
                    required: match route_is_exempt(route.method, route.path) {
                        true => Vec::new(),
                        false => route_modules(route.path),
                    },
                });
            }
        }
        Ok(Self {
            modules,
            operations,
            routes,
            jobs,
            records,
            switches,
            wake_jobs: Box::new(wake_jobs),
            transition: tokio::sync::Mutex::new(()),
        })
    }

    fn on(&self, module: ModuleId) -> bool {
        self.switches.enabled(module)
    }

    /// The `tools/list` of this moment, among the [`published`].
    pub fn tools(&self) -> Vec<JsValue> {
        let collaboration = self.switches.collaboration();
        let visible = |tool: &&JsValue| {
            name_of(tool).is_some_and(|name| {
                operation_modules(&name).iter().all(|id| self.on(*id))
                    && (collaboration || !is_collaboration_tool(&name))
            })
        };
        TOOLS.iter().filter(visible).cloned().collect()
    }

    pub fn is_read(&self, operation: &str) -> bool {
        self.operations
            .get(operation)
            .is_some_and(|(_, operation)| operation.read)
    }

    pub async fn call(&self, mut call: Call) -> Result<JsValue, ContractError> {
        let name = call.operation.clone();
        let argument = |raw: &Option<JsValue>, key: &str| raw.as_ref()?.get(key).cloned();
        let has_jira = truthy(argument(&call.raw, "jira").as_ref());
        ensure_operation(&name, has_jira, |id| self.on(id)).map_err(|off| off.error)?;

        let known = self.operations.get(name.as_str()).copied();
        let (read, scoped) = known.map_or((false, false), |(_, op)| (op.read, op.scoped));
        if scoped {
            call = self.records.read_scope(call).await?;
        }
        if !read && !CLEANUP.contains(&name.as_str()) {
            self.records.writable(call.raw.as_ref()).await?;
        }
        let guide = || {
            let section = argument(&call.raw, "section");
            section != Some(JsValue::String("memory-tools".into()))
        };
        if is_collaboration_tool(&name) || (name == "skill_reference" && guide()) {
            let message = "La colaboración está desactivada en Ajustes";
            check(self.switches.collaboration(), message, 403)?;
        }
        if name.starts_with("chat_") {
            let identified = call.caller.actor != MCP_ACTOR || call.caller.agent.is_some();
            check(identified, NO_IDENTITY, 403)?;
        }

        let module = match known {
            Some((module, operation)) => {
                if let Some(schema) = operation.input {
                    let raw = match &call.raw {
                        None | Some(JsValue::Null) => Value::Object(serde_json::Map::new()),
                        Some(raw) => raw.to_serde(),
                    };
                    call.input = schema.parse(Some(&raw))?;
                    if let Some(agent) = &call.caller.agent
                        && self.on(ModuleId::Agents)
                        && !OWN_SESSION.contains(&name.as_str())
                        && !name.starts_with("schedule_")
                    {
                        self.records.touch_session(agent).await?;
                    }
                }
                module
            }
            None => self.owner_of_prefix(&name)?,
        };
        let result = self.modules[module].call(call).await?;
        if known.is_some_and(|(_, operation)| operation.wakes_jobs) {
            (self.wake_jobs)();
        }
        Ok(result)
    }

    /// The first notice a module has for the agent that called `operation`.
    pub async fn notice(
        &self,
        operation: &str,
        raw: Option<&JsValue>,
        result: &JsValue,
        agent: Option<&AgentContext>,
    ) -> Result<Option<JsValue>, ContractError> {
        for module in &self.modules {
            let notice = module.notice(operation, raw, result, agent).await?;
            if notice.is_some() {
                return Ok(notice);
            }
        }
        Ok(None)
    }

    fn owner_of_prefix(&self, name: &str) -> Result<usize, ContractError> {
        let owns = |module: &Arc<dyn Module>| {
            let mut prefixes = module.prefixes().iter();
            prefixes.any(|prefix| name.starts_with(prefix))
        };
        self.modules.iter().position(owns).ok_or_else(|| {
            // A tool whose module is not here is a defect of the build, not of the request.
            match tool(name) {
                Some(_) => ContractError::internal(),
                None => ContractError::new(404, "Operación de memoria inexistente"),
            }
        })
    }

    pub fn routes(&self) -> impl Iterator<Item = (RouteId, &'static Route)> {
        let routes = self.routes.iter().enumerate();
        routes.map(|(index, mounted)| (RouteId(index), mounted.route))
    }

    /// Authorizes, checks the switches and runs a route, in that order.
    pub async fn handle(
        &self,
        id: RouteId,
        mut request: Request,
        doors: &dyn Doors,
    ) -> Result<Response, ContractError> {
        let mounted = self.routes.get(id.0).ok_or_else(ContractError::internal)?;
        let module = &self.modules[mounted.module];
        match mounted.route.access {
            Access::Module => module.authorize(mounted.route, &request).await?,
            Access::Session => request.actor = Some(doors.session(&request).await?),
            Access::Update => doors.update(&request).await?,
            Access::Handler | Access::Open => {}
        }
        if let Err(Disabled { module, error }) =
            ensure_enabled(&mounted.required, |module| self.on(module))
        {
            // Nobody unknown learns which modules are off.
            if mounted.route.access == Access::Handler {
                doors.known(&request).await?;
            }
            return Ok(disabled(module, error));
        }
        module.handle(mounted.route, request).await
    }

    /// The module that runs a job.
    pub fn job_module(&self, kind: &str) -> Option<&Arc<dyn Module>> {
        self.jobs.get(kind).map(|index| &self.modules[*index])
    }

    pub fn job_enabled(&self, kind: &str) -> bool {
        job_modules(kind).iter().all(|module| self.on(*module))
    }

    /// Kinds that stay in the queue: their module is off, or it is not in this build.
    pub fn blocked_jobs(&self) -> Vec<&'static str> {
        let kinds = MODULES
            .iter()
            .flat_map(|module| module.jobs.iter().map(|kind| (module.id, *kind)));
        kinds
            .filter(|(module, kind)| !self.on(*module) || !self.jobs.contains_key(kind))
            .map(|(_, kind)| kind)
            .collect()
    }

    /// Lets every module queue what is due; returns the earliest instant they gave.
    pub async fn schedule(&self) -> Result<Option<i64>, ContractError> {
        let mut next: Option<i64> = None;
        for module in &self.modules {
            if module.schedule_requires().iter().all(|id| self.on(*id))
                && let Some(at) = module.schedule().await?
            {
                next = Some(next.map_or(at, |next| next.min(at)));
            }
        }
        Ok(next)
    }

    /// To be called once the preference is stored.
    pub async fn modules_changed(&self, changed: ModuleId) -> Result<(), ContractError> {
        let _turn = self.transition.lock().await;
        for module in &self.modules {
            module.modules_changed(changed).await?;
        }
        Ok(())
    }

    /// Closes every module, and then returns the first failure.
    pub async fn close(&self) -> Result<(), ContractError> {
        self.every(|module| module.close()).await
    }

    pub fn start(&self) {
        for module in &self.modules {
            module.start();
        }
    }

    pub async fn tidy(&self) -> Result<(), ContractError> {
        self.every(|module| module.tidy()).await
    }

    pub async fn resume(&self) -> Result<(), ContractError> {
        self.every(|module| module.resume()).await
    }

    /// The first failure, with every module called.
    async fn every<'a>(
        &'a self,
        step: impl Fn(&'a dyn Module) -> Reply<'a, ()>,
    ) -> Result<(), ContractError> {
        let mut first = Ok(());
        for module in &self.modules {
            let done = step(module.as_ref()).await;
            if first.is_ok() {
                first = done;
            }
        }
        first
    }

    pub async fn prepare(&self) -> Result<(), ContractError> {
        for module in &self.modules {
            module.prepare().await?;
        }
        Ok(())
    }

    pub async fn pause(&self) -> Result<(), ContractError> {
        for module in &self.modules {
            module.pause().await?;
        }
        Ok(())
    }

    pub async fn busy(&self) -> Result<Busy, ContractError> {
        let mut total = Busy::default();
        for module in &self.modules {
            let busy = module.busy().await?;
            total.fleet += busy.fleet;
            total.work += busy.work;
        }
        Ok(total)
    }
}

/// Every tool, whether or not its module is on.
pub fn published() -> &'static [JsValue] {
    &TOOLS
}

/// Name and description of every tool, whether or not its module is on.
pub(crate) fn described_tools() -> impl Iterator<Item = (String, String)> {
    let text = |tool: &JsValue, key: &str| tool.get(key)?.as_str_units()?.to_utf8();
    TOOLS
        .iter()
        .filter_map(move |tool| Some((text(tool, "name")?, text(tool, "description")?)))
}

fn name_of(tool: &JsValue) -> Option<String> {
    tool.get("name")?.as_str_units()?.to_utf8()
}

fn tool(name: &str) -> Option<&'static JsValue> {
    TOOLS
        .iter()
        .find(|tool| name_of(tool).as_deref() == Some(name))
}

/// What a route answers when a module it needs is off.
pub fn disabled(module: ModuleId, error: ContractError) -> Response {
    let text = |value: &str| JsValue::String(value.into());
    Response::json(
        error.status,
        JsValue::Object(vec![
            (
                "code".into(),
                text(error.code.as_deref().unwrap_or_default()),
            ),
            ("module".into(), text(module.as_str())),
            ("detail".into(), text(&error.message)),
        ]),
    )
}
