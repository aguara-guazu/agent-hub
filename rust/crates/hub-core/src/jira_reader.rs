//! Reads the issues of Jira through the Atlassian server that the person has in the catalog.

use std::collections::HashSet;
use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::modules::ModuleId;
use hub_gateway::runtime::{CallResult, result_text};
use hub_js::{JsValue, parse, stringify};
use hub_memory::data::{js, object, string, to_text, truthy};
use hub_memory::error::Error;
use hub_memory::projects::tasks::jira::{JiraPages, JiraReader, JiraRequest};
use hub_memory::{JobFailure, Reply, Switches};
use regress::Regex;
use url::Url;

use crate::upstream::{Upstream, Usable};

const SEARCH: &str = "searchJiraIssuesUsingJql";
const RESOURCES: &str = "getAccessibleAtlassianResources";
const FIELDS: [&str; 10] = [
    "summary",
    "description",
    "status",
    "issuetype",
    "priority",
    "assignee",
    "duedate",
    "updated",
    "project",
    "issuelinks",
];
const PAGE: usize = 100;
/// Of those that one request names.
const ISSUES: usize = 30;

const OFF: &str = "La conexión MCP está desactivada en Ajustes";
const NO_SERVER: &str = "Conecta Atlassian Rovo en MCP servers y habilita la consulta de issues y \
                         sitios, o configura un conector Jira con token en Fuentes y ajustes.";
const NOT_ALLOWED: &str =
    "La cuenta conectada por MCP no tiene permisos para esta consulta en Jira.";
const NOT_COMPLETED: &str = "Jira no pudo completar la consulta. Revisa la conexión de Atlassian \
                             en MCP servers y vuelve a intentar.";
const UNREACHABLE: &str = "No se pudo consultar Jira. Revisa la conexión de Atlassian en MCP \
                           servers y vuelve a intentar.";
const NOT_JSON: &str = "Jira devolvió una respuesta no válida para sincronizar tareas";
const TURNED_OFF: &str = "La herramienta de Jira fue deshabilitada durante la sincronización";
const NO_SITES_ALLOWED: &str =
    "La cuenta conectada por MCP no tiene permisos para consultar los sitios de Jira.";
const NO_ACCOUNT: &str = "No se pudo consultar la cuenta de Atlassian. Revisa su conexión en MCP \
                          servers y vuelve a sincronizar.";
const NO_SITE: &str = "La cuenta de Atlassian conectada no tiene acceso al sitio Jira del \
                       proyecto. Revisa el sitio y la cuenta en MCP servers.";
const MANY_SITES: &str = "Hay varios sitios Jira disponibles. Indica el sitio del proyecto antes \
                          de sincronizar.";

#[allow(clippy::expect_used)]
fn regex(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).expect("constant pattern")
}

static KEY: LazyLock<Regex> = LazyLock::new(|| regex("^[A-Z][A-Z0-9_]{0,19}$", ""));
static ISSUE: LazyLock<Regex> = LazyLock::new(|| regex(r"^[A-Z][A-Z0-9_]{0,19}-\d{1,9}$", ""));
static WORDS: LazyLock<Regex> = LazyLock::new(|| regex(r"[\p{L}\p{N}]+", "u"));
static DENIED: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\b(?:forbidden|unauthorized|HTTP\s+40[13])\b", "i"));

fn refused<T>(status: u16, message: &str) -> Result<T, ContractError> {
    Err(ContractError::new(status, message))
}

fn search(request: &JiraRequest) -> Result<String, ContractError> {
    let mut filters = Vec::new();
    if let Some(key) = request.key.as_deref().filter(|key| !key.is_empty()) {
        if KEY.find(key).is_none() {
            return refused(422, "Clave de proyecto Jira no válida");
        }
        filters.push(format!("project = \"{key}\""));
    }
    if !request.issues.is_empty() {
        let known = |key: &String| ISSUE.find(key).is_some();
        if request.issues.len() > ISSUES || !request.issues.iter().all(known) {
            return refused(422, "Claves de Jira no válidas");
        }
        let keys = request.issues.iter().map(|key| format!("\"{key}\""));
        filters.push(format!("key IN ({})", keys.collect::<Vec<_>>().join(", ")));
    }
    let company = request.company.as_deref();
    if let Some(company) = company.filter(|company| !company.is_empty()) {
        // A phrase of Lucene in a string of JQL: only words of the name enter in either.
        let words = WORDS.find_iter(company);
        let words = words.filter_map(|found| company.get(found.range()));
        let phrase = words.collect::<Vec<_>>().join(" ");
        if phrase.is_empty() || phrase.encode_utf16().count() > 160 {
            return refused(422, "Nombre de empresa no válido para buscar en Jira");
        }
        filters.push(format!(
            "text ~ {}",
            stringify(&js(format!("\"{phrase}\"")))
        ));
    }
    if filters.is_empty() {
        let message = "Indicá el proyecto, la empresa o el ticket de Jira";
        return refused(422, message);
    }
    if let Some(minutes) = request.updated_minutes.filter(|minutes| *minutes > 0) {
        filters.push(format!("updated >= -{minutes}m"));
    }
    Ok(format!("{} ORDER BY key ASC", filters.join(" AND ")))
}

fn status(detail: Option<&JsValue>) -> Option<f64> {
    let field = |name: &str| {
        let value = detail?.get(name)?;
        (!matches!(value, JsValue::Null)).then_some(value)
    };
    match field("statusCode").or_else(|| field("status"))? {
        JsValue::Number(number) => Some(*number),
        text => to_text(text).trim().parse().ok(),
    }
}

/// What a tool answered. Some servers give their errors as text.
fn answered(result: CallResult) -> Result<JsValue, ContractError> {
    let text = result_text(&result);
    if result.is_error {
        let detail = result.structured_content.or_else(|| parse(&text).ok());
        let status = status(detail.as_ref());
        if status == Some(401.0) || status == Some(403.0) || DENIED.find(&text).is_some() {
            return refused(403, NOT_ALLOWED);
        }
        return refused(502, NOT_COMPLETED);
    }
    match result.structured_content {
        Some(content) => Ok(content),
        None => parse(&text).or_else(|_| refused(502, NOT_JSON)),
    }
}

/// The address of a site of Atlassian.
fn site(address: Option<&JsValue>) -> Option<String> {
    let url = Url::parse(&address.map(to_text)?).ok()?;
    let known = url.scheme() == "https" && url.host_str()?.ends_with(".atlassian.net");
    known.then(|| url.origin().ascii_serialization())
}

struct Site {
    server: String,
    cloud: String,
    address: String,
}

/// `length` of a list or a text, when it is not zero.
fn some(page: &JsValue, name: &str) -> bool {
    match page.get(name) {
        Some(JsValue::Array(items)) => !items.is_empty(),
        Some(JsValue::String(_)) => truthy(page.get(name)),
        _ => false,
    }
}

fn number(page: &JsValue, name: &str) -> Option<f64> {
    match page.get(name) {
        Some(JsValue::Number(number)) => Some(*number),
        _ => None,
    }
}

impl Upstream {
    fn atlassian(&self, agent: Option<&str>) -> Result<Vec<Usable>, Error> {
        let switches = self.switches();
        if !switches.enabled(ModuleId::Mcp) || !switches.enabled(ModuleId::Connections) {
            return Err(ContractError::coded(409, OFF, "module_disabled").into());
        }
        self.servers(agent)
    }

    /// What is turned off or put in quarantine while a long reading goes on takes effect in its
    /// next page.
    async fn ask(
        &self,
        agent: Option<&str>,
        server: &str,
        tool: &str,
        arguments: JsValue,
    ) -> Result<JsValue, Error> {
        let servers = self.atlassian(agent)?.into_iter();
        let mut servers = servers.filter(|one| one.id == server && one.has(tool));
        let Some(server) = servers.next() else {
            return Err(ContractError::new(403, TURNED_OFF).into());
        };
        match self.call(agent, &server, tool, arguments).await {
            Ok(result) => Ok(answered(result)?),
            Err(_) => Err(ContractError::new(502, UNREACHABLE).into()),
        }
    }

    /// The only site that serves for `wanted`.
    async fn site(&self, agent: Option<&str>, wanted: Option<&str>) -> Result<Site, Error> {
        let servers = self.atlassian(agent)?.into_iter();
        let servers = servers.filter(|server| server.has(SEARCH) && server.has(RESOURCES));
        let servers: Vec<_> = servers.filter(|server| self.is_open(server)).collect();
        if servers.is_empty() {
            return Err(ContractError::new(409, NO_SERVER).into());
        }
        let wanted = wanted.filter(|wanted| !wanted.is_empty());
        let wanted = wanted.map(|wanted| site(Some(&js(wanted))));
        let mut sites: Vec<Site> = Vec::new();
        let (mut unavailable, mut denied) = (false, false);
        for server in servers {
            let resources = match self.ask(agent, &server.id, RESOURCES, object([])).await {
                Ok(JsValue::Array(resources)) => resources,
                Err(Error::Refused(error)) if error.status == 403 => {
                    denied = true;
                    continue;
                }
                Ok(_) | Err(_) => {
                    unavailable = true;
                    continue;
                }
            };
            for resource in &resources {
                let Some(address) = site(resource.get("url")) else {
                    continue;
                };
                let Some(cloud) = string(resource.get("id")) else {
                    continue;
                };
                if wanted
                    .as_ref()
                    .is_some_and(|wanted| wanted.as_ref() != Some(&address))
                {
                    continue;
                }
                let reads = |scope: &JsValue| {
                    string(Some(scope)).is_some_and(|scope| scope.contains("jira"))
                };
                if let Some(JsValue::Array(scopes)) = resource.get("scopes")
                    && !scopes.iter().any(reads)
                {
                    continue;
                }
                if sites.iter().all(|site| site.address != address) {
                    sites.push(Site {
                        server: server.id.clone(),
                        cloud,
                        address,
                    });
                }
            }
        }
        let (status, message) = match (sites.len(), unavailable, denied) {
            (0, false, true) => (403, NO_SITES_ALLOWED),
            (0, true, _) => (502, NO_ACCOUNT),
            (0, false, false) => (409, NO_SITE),
            _ => (409, MANY_SITES),
        };
        match (sites.pop(), sites.is_empty()) {
            (Some(site), true) => Ok(site),
            _ => Err(ContractError::new(status, message).into()),
        }
    }

    async fn issues(&self, request: JiraRequest, pages: &dyn JiraPages) -> Result<(), JobFailure> {
        let jql = search(&request)?;
        let agent = request.agent.as_deref();
        let site = self.site(agent, request.site.as_deref()).await?;
        let (mut seen, mut count) = (HashSet::new(), 0);
        let mut next: Option<String> = None;
        loop {
            let mut arguments = vec![
                ("cloudId".into(), js(site.cloud.as_str())),
                ("jql".into(), js(jql.as_str())),
                ("fields".into(), JsValue::Array(FIELDS.map(js).to_vec())),
                ("maxResults".into(), JsValue::Number(PAGE as f64)),
            ];
            if let Some(next) = &next {
                arguments.push(("nextPageToken".into(), js(next.as_str())));
            }
            let arguments = JsValue::Object(arguments);
            let page = self.ask(agent, &site.server, SEARCH, arguments).await?;
            let issues = match page.get("issues") {
                Some(JsValue::Array(issues))
                    if !some(&page, "warningMessages") && !some(&page, "errorMessages") =>
                {
                    issues.clone()
                }
                _ => {
                    let message = "Jira no devolvió una página de issues válida para este alcance";
                    return Err(ContractError::new(502, message).into());
                }
            };
            let last = match page.get("isLast") {
                Some(JsValue::Bool(last)) => Some(*last),
                _ => None,
            };
            let cursor = page
                .get("nextPageToken")
                .filter(|cursor| truthy(Some(cursor)));
            if last == Some(true) && cursor.is_some() {
                let message = "Jira devolvió un final de paginación contradictorio";
                return Err(ContractError::new(502, message).into());
            }
            let read = issues.len();
            pages.page(issues, &site.address).await?;
            count += read;
            let Some(cursor) = cursor else {
                let total = number(&page, "total");
                let size = number(&page, "maxResults").unwrap_or(PAGE as f64);
                let unsaid = last.is_none() && page.get("total").is_none();
                if last == Some(false)
                    || total.is_some_and(|total| (count as f64) < total)
                    || (unsaid && read as f64 >= size)
                {
                    let message = "Jira no devolvió el cursor para completar la sincronización";
                    return Err(ContractError::new(502, message).into());
                }
                return Ok(());
            };
            match string(Some(cursor)).filter(|cursor| seen.insert(cursor.clone())) {
                Some(cursor) => next = Some(cursor),
                None => {
                    let message = "Jira repitió un cursor de búsqueda";
                    return Err(ContractError::new(502, message).into());
                }
            }
        }
    }
}

impl JiraReader for Upstream {
    fn read<'a>(
        &'a self,
        request: JiraRequest,
        pages: &'a dyn JiraPages,
    ) -> Reply<'a, (), JobFailure> {
        Box::pin(self.issues(request, pages))
    }
}
