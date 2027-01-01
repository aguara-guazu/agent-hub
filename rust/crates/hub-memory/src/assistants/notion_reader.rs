//! The contracts of a Notion base, read through the MCP tools `fetch` and `query`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::assistants::notion_id;
use regress::Regex;
use serde_json::{Map, Value, json};

use super::{trimmed, unaccented};
use crate::cancel::Cancel;
use crate::data::{head, js, to_text, truthy};
use crate::error::{Error, Result};
use crate::module::Reply;

const PAGE: usize = 50;
const MOST_ROWS: usize = 20_000;
/// Project pages asked for at once when only a view is readable.
const TOGETHER: usize = 3;
const MOST_IDS_PER_QUERY: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Fetch,
    Query,
}

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Query => "query",
        }
    }
}

/// The Notion tools of the MCP server, answering with the parsed result.
pub trait NotionRead: Send + Sync {
    fn read<'a>(
        &'a self,
        tool: Tool,
        args: &'a Value,
        cancel: &'a Cancel,
    ) -> Reply<'a, Value, Error>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRef {
    pub id: Option<String>,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct ContractRow {
    /// A `ProjectContract`, with the property order stored by 1.0.3.
    pub contract: Value,
    pub projects: Vec<ProjectRef>,
}

#[derive(Clone)]
struct Column {
    name: String,
    kind: String,
    source: Option<String>,
}

#[derive(Clone)]
struct Source {
    url: String,
    columns: Vec<Column>,
    view: Option<String>,
}

fn require(holds: bool, status: u16, message: &str) -> Result<()> {
    if holds {
        Ok(())
    } else {
        Err(refused(status, message))
    }
}

fn refused(status: u16, message: impl Into<String>) -> Error {
    ContractError::new(status, message).into()
}

fn halted(cancel: &Cancel) -> Result<()> {
    require(!cancel.is_cancelled(), 500, "This operation was aborted")
}

fn parsed(text: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|e| refused(500, e.to_string()))
}

/// `String(value ?? '')`.
fn coerced(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        value => to_text(&js(value.clone())),
    }
}

fn truthy_value(value: &Value) -> bool {
    truthy(Some(&js(value.clone())))
}

fn normalized(value: &str) -> String {
    unaccented(&trimmed(value).to_lowercase())
}

fn flat_id(id: &str) -> String {
    id.replace('-', "")
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

fn marks(count: usize) -> String {
    vec!["?"; count].join(",")
}

fn id_column(column: &str) -> String {
    format!("substr(replace(lower({column}),'-',''),-32)")
}

fn pattern(source: &'static str, flags: &str) -> Option<Regex> {
    Regex::with_flags(source, flags).ok()
}

fn captured<'a>(regex: &LazyLock<Option<Regex>>, text: &'a str) -> Option<&'a str> {
    let found = regex.as_ref()?.find(text)?;
    text.get(found.group(1)?)
}

/// The text up to the last `closing` tag. Past it, each opening tag would make its pattern read to
/// the end of the page before failing. `closing` is written in lowercase.
fn closed<'a>(text: &'a str, closing: &str) -> &'a str {
    let end = text.to_ascii_lowercase().rfind(closing);
    &text[..end.map_or(0, |at| at + closing.len())]
}

/// The unfiltered, ungrouped table view of `collection` that a page declares.
fn complete_table(document: &str, collection: &str) -> Result<Option<String>> {
    static VIEW: LazyLock<Option<Regex>> = LazyLock::new(|| {
        pattern(
            r#"<view url="\{*(view:\/\/[a-f\d-]+)\}*">([\s\S]*?)<\/view>"#,
            "i",
        )
    });
    let tags = closed(document, "</view>");
    for found in VIEW.iter().flat_map(|p| p.find_iter(tags)) {
        let part = |group| found.group(group).and_then(|range| document.get(range));
        let (Some(url), Some(body)) = (part(1), part(2)) else {
            continue;
        };
        let view: Value = parsed(trimmed(body))?;
        let holds = |name: &str| truthy_value(&view[name]);
        let listed = |name: &str| match &view[name] {
            Value::Array(items) => !items.is_empty(),
            Value::String(text) => !text.is_empty(),
            other => truthy_value(&other["length"]),
        };
        if coerced(&view["dataSourceUrl"]).replace(['{', '}'], "") == collection
            && view["type"] == "table"
            && !holds("groupBy")
            && !holds("advancedFilter")
            && !listed("simpleFilters")
            && !holds("filter")
            && !listed("filters")
        {
            return Ok(Some(url.to_owned()));
        }
    }
    Ok(None)
}

/// The URL and the content of the only data source of a page.
fn declared_source(document: &str) -> (Option<&str>, Option<&str>) {
    static DECLARED: LazyLock<Option<Regex>> = LazyLock::new(|| {
        pattern(
            r#"<data-source url="\{*(collection:\/\/[a-f\d-]+)\}*">([\s\S]*?)<\/data-source>"#,
            "i",
        )
    });
    let tags = closed(document, "</data-source>");
    let mut declared = DECLARED.iter().flat_map(|p| p.find_iter(tags));
    let (only, more) = (declared.next(), declared.next());
    let part = |group| {
        let found = only.as_ref().filter(|_| more.is_none())?;
        document.get(found.group(group)?)
    };
    (part(1), part(2))
}

fn declared_state(body: &str) -> Option<&str> {
    static STATE: LazyLock<Option<Regex>> =
        LazyLock::new(|| pattern(r"<data-source-state>([\s\S]*?)<\/data-source-state>", ""));
    captured(&STATE, closed(body, "</data-source-state>")).map(trimmed)
}

async fn source(read: &dyn NotionRead, reference: &str, cancel: &Cancel) -> Result<Source> {
    let args = json!({ "id": reference });
    let result = read.read(Tool::Fetch, &args, cancel).await?;
    let document = coerced(&result["text"]);
    let (url, body) = declared_source(&document);
    let (Some(url), Some(body)) = (url, body) else {
        return Err(refused(
            422,
            "Notion requiere una base con una sola fuente o el enlace collection:// de la fuente de contratos",
        ));
    };
    let state = declared_state(body).filter(|state| !state.is_empty());
    let (Some(_), Some(state)) = (notion_id(url), state) else {
        return Err(refused(
            502,
            "No se pudo leer el esquema de la base de Notion",
        ));
    };
    let state: Value = parsed(state)?;
    let columns: Vec<Column> = state["schema"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, raw)| Column {
            name: name.clone(),
            kind: coerced(&raw["type"]),
            source: raw["dataSourceUrl"]
                .as_str()
                .filter(|url| !url.is_empty())
                .map(str::to_owned),
        })
        .collect();
    require(
        !columns.is_empty(),
        502,
        "Notion no devolvió las propiedades de la base",
    )?;
    let mut view = complete_table(&document, url)?;
    let parent = coerced(&result["url"]);
    if view.is_none()
        && result["metadata"]["type"] == "data_source"
        && notion_id(&parent).is_some_and(|parent| Some(parent) != notion_id(url))
    {
        let args = json!({ "id": result["url"] });
        let database = read.read(Tool::Fetch, &args, cancel).await;
        match database.and_then(|database| complete_table(&coerced(&database["text"]), url)) {
            Ok(found) => view = found,
            // A shared data source can be readable even when its parent database is private.
            Err(_) => halted(cancel)?,
        }
    }
    Ok(Source {
        url: url.to_owned(),
        columns,
        view,
    })
}

fn find<'a>(source: &'a Source, names: &[&str], kinds: &[&str]) -> Option<&'a Column> {
    let fits = |column: &&Column| kinds.contains(&column.kind.as_str());
    if names.is_empty() {
        return source.columns.iter().find(fits);
    }
    names.iter().find_map(|name| {
        let name = normalized(name);
        source
            .columns
            .iter()
            .find(|column| normalized(&column.name) == name && fits(column))
    })
}

fn column<'a>(source: &'a Source, names: &[&str], kinds: &[&str]) -> Result<&'a Column> {
    find(source, names, kinds).ok_or_else(|| {
        let wanted = names
            .first()
            .filter(|name| !name.is_empty())
            .or_else(|| kinds.first())
            .copied()
            .unwrap_or_default();
        refused(422, format!("Falta la propiedad de Notion «{wanted}»"))
    })
}

/// Notion can return fewer rows than the SQL LIMIT on the current plan, so it advances by the rows
/// actually read.
async fn rows(
    read: &dyn NotionRead,
    source: &Source,
    fields: &[(&str, Option<&str>)],
    filter: &str,
    params: &[String],
    cancel: &Cancel,
    include: &(dyn Fn(&Value) -> bool + Sync),
) -> Result<Vec<Value>> {
    let (mut all, mut seen, mut cursors) = (Vec::new(), HashSet::new(), HashSet::new());
    let mut cursor: Option<String> = None;
    let select: Vec<String> = fields
        .iter()
        .map(|(alias, name)| {
            let value = name.filter(|n| !n.is_empty()).map(quoted);
            format!(
                "{} AS {}",
                value.unwrap_or_else(|| "NULL".to_owned()),
                quoted(alias)
            )
        })
        .collect();
    let select = select.join(", ");
    loop {
        halted(cancel)?;
        let data = if let Some(view) = &source.view {
            let mut data = json!({ "mode": "view", "view_url": view });
            if let Some(cursor) = &cursor {
                data["start_cursor"] = json!(cursor);
            }
            data
        } else {
            let query = format!(
                "SELECT url, {select} FROM {} WHERE {filter} ORDER BY url LIMIT {PAGE} OFFSET {}",
                quoted(&source.url),
                seen.len()
            );
            json!({ "mode": "sql", "data_source_urls": [source.url], "query": query, "params": params })
        };
        let args = json!({ "data": data });
        let page = read.read(Tool::Query, &args, cancel).await?;
        let (Some(results), Some(more)) = (page["results"].as_array(), page["has_more"].as_bool())
        else {
            return Err(refused(
                502,
                "Notion no confirmó una lectura completa de contratos",
            ));
        };
        for row in results {
            let id = notion_id(&coerced(&row["url"]));
            require(
                id.is_some_and(|id| seen.insert(id)),
                502,
                "Notion devolvió filas de contratos incompletas o repetidas",
            )?;
            if source.view.is_none() {
                all.push(row.clone());
                continue;
            }
            let mut selected = Map::new();
            selected.insert("url".to_owned(), row["url"].clone());
            for (alias, name) in fields {
                let value = name.filter(|n| !n.is_empty()).map(|name| &row[name]);
                selected.insert((*alias).to_owned(), value.cloned().unwrap_or(Value::Null));
            }
            let selected = Value::Object(selected);
            if include(&selected) {
                all.push(selected);
            }
        }
        if !more && (source.view.is_some() || results.len() < PAGE) {
            return Ok(all);
        }
        require(
            !results.is_empty() && seen.len() <= MOST_ROWS,
            502,
            "No se pudo completar la paginación de Notion",
        )?;
        if source.view.is_some() {
            let next = page["next_cursor"]
                .as_str()
                .filter(|next| !next.is_empty() && !cursors.contains(*next));
            let next = next.ok_or_else(|| {
                refused(502, "Notion no confirmó la página siguiente de la vista")
            })?;
            cursors.insert(next.to_owned());
            cursor = Some(next.to_owned());
        }
    }
}

/// The non-empty strings of a property that arrives as a value, an array or a JSON array.
fn list(value: &Value) -> Result<Vec<String>> {
    let decoded: Value;
    let value = match value.as_str() {
        Some(text) if trimmed(text).starts_with('[') => {
            decoded = parsed(text)?;
            &decoded
        }
        _ => value,
    };
    let items = match value {
        Value::Array(items) => items.as_slice(),
        one => std::slice::from_ref(one),
    };
    Ok(items
        .iter()
        .filter_map(Value::as_str)
        .filter(|item| !trimmed(item).is_empty())
        .map(str::to_owned)
        .collect())
}

fn day(value: &Value) -> Result<Option<String>> {
    static DAY: LazyLock<Option<Regex>> = LazyLock::new(|| pattern(r"^\d{4}-\d\d-\d\d$", ""));
    if value.is_null() || value == "" {
        return Ok(None);
    }
    let date = head(&coerced(value), 10).to_string_lossy();
    let shaped = DAY.as_ref().is_some_and(|p| p.find(&date).is_some());
    let real = hub_js::parse_date(&date)
        .and_then(hub_js::iso_string)
        .is_some_and(|iso| iso.starts_with(&date));
    require(
        shaped && real,
        502,
        "Notion devolvió una fecha contractual inválida",
    )?;
    Ok(Some(date))
}

/// The page titles of the projects the contracts refer to.
async fn project_names(
    read: &dyn NotionRead,
    base: &Source,
    column_source: &str,
    ids: &[String],
    cancel: &Cancel,
) -> Result<HashMap<String, String>> {
    static PARENT: LazyLock<Option<Regex>> =
        LazyLock::new(|| pattern(r#"<parent-data-source url="\{*([^"}]+)\}*""#, ""));
    let mut names = HashMap::new();
    if base.view.is_some() {
        // A full client directory can exceed Notion's mention limit, so only referenced pages are read.
        let page_name = |id: Option<&String>| {
            let id = id.cloned();
            async move {
                let Some(id) = id else {
                    return Ok(None);
                };
                let args = json!({ "id": id });
                let page = read.read(Tool::Fetch, &args, cancel).await?;
                let document = coerced(&page["text"]);
                let title = page["title"].as_str();
                let confirmed = page["metadata"]["type"] == "page"
                    && notion_id(&coerced(&page["url"])).as_deref() == Some(id.as_str())
                    && captured(&PARENT, &document) == Some(column_source);
                match title.filter(|_| confirmed) {
                    Some(title) => Ok(Some((id, trimmed(title).to_owned()))),
                    None => Err(refused(
                        502,
                        "Notion no pudo confirmar la ficha del proyecto relacionado",
                    )),
                }
            }
        };
        for group in ids.chunks(TOGETHER) {
            // The three requests are sent even when one of them fails.
            let (first, second, third) = tokio::join!(
                page_name(group.first()),
                page_name(group.get(1)),
                page_name(group.get(2))
            );
            for found in [first, second, third] {
                names.extend(found?);
            }
        }
        return Ok(names);
    }
    let mut projects = source(read, column_source, cancel).await?;
    let title = column(&projects, &[], &["title"])?.name.clone();
    projects.view = None;
    for group in ids.chunks(MOST_IDS_PER_QUERY) {
        let group: Vec<String> = group.iter().map(|id| flat_id(id)).collect();
        let filter = format!("{} IN ({})", id_column("url"), marks(group.len()));
        let fields = [("name", Some(title.as_str()))];
        for row in rows(read, &projects, &fields, &filter, &group, cancel, &|_| true).await? {
            if let Some(id) = notion_id(&coerced(&row["url"])) {
                names.insert(id, trimmed(&coerced(&row["name"])).to_owned());
            }
        }
    }
    Ok(names)
}

/// `settings` is the `notion_contracts` of a parsed portfolio policy.
pub async fn read_notion_contracts(
    read: &dyn NotionRead,
    settings: &Value,
    cancel: &Cancel,
) -> Result<Vec<ContractRow>> {
    let database = settings["database"].as_str().unwrap_or_default();
    let base = source(read, database, cancel).await?;
    let chosen: Vec<&str> = settings["areas"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let wanted = settings["area_property"].as_str().unwrap_or_default();
    let area_names: &[&str] = if wanted.is_empty() {
        &[
            "Área",
            "Area",
            "Departamento",
            "Department",
            "Tipo",
            "Service",
        ]
    } else {
        std::slice::from_ref(&wanted)
    };
    let area = column(
        &base,
        area_names,
        &["relation", "select", "multi_select", "text"],
    )?;
    let project = column(
        &base,
        &[
            "Proyecto", "Project", "Cliente", "Client", "Empresa", "Company",
        ],
        &["relation", "text", "select"],
    )?;
    let title = column(&base, &[], &["title"])?;
    let selection: HashMap<String, &str> = chosen.iter().map(|n| (normalized(n), *n)).collect();
    // Keeps the order of the relation rows, which is the order of the query parameters.
    let mut relation_names: Vec<(String, String)> = Vec::new();
    let area_column = quoted(&area.name);
    let (filter, params) = if area.kind == "relation" {
        let related = area
            .source
            .as_deref()
            .ok_or_else(|| refused(502, "Notion no indicó la base relacionada con el área"))?;
        let types = source(read, related, cancel).await?;
        let name = column(&types, &[], &["title"])?.name.clone();
        let fields = [("name", Some(name.as_str()))];
        for row in rows(read, &types, &fields, "1=1", &[], cancel, &|_| true).await? {
            let name = coerced(&row["name"]);
            if !selection.contains_key(&normalized(&name)) {
                continue;
            }
            let Some(id) = notion_id(&coerced(&row["url"])) else {
                continue;
            };
            match relation_names.iter_mut().find(|(known, _)| *known == id) {
                Some(entry) => entry.1 = name,
                None => relation_names.push((id, name)),
            }
        }
        let found: HashSet<String> = relation_names.iter().map(|(_, n)| normalized(n)).collect();
        require(
            found.len() == selection.len(),
            422,
            &format!(
                "Notion no encontró todas las áreas elegidas en la relación {}",
                area.name
            ),
        )?;
        let params: Vec<String> = relation_names.iter().map(|(id, _)| flat_id(id)).collect();
        let filter = format!(
            "EXISTS (SELECT 1 FROM json_each({area_column}) area WHERE {} IN ({}))",
            id_column("area.value"),
            marks(params.len())
        );
        (filter, params)
    } else {
        let params: Vec<String> = chosen
            .iter()
            .map(|a| trimmed(&a.to_lowercase()).to_owned())
            .collect();
        let list = marks(params.len());
        let filter = if area.kind == "multi_select" {
            format!(
                "EXISTS (SELECT 1 FROM json_each({area_column}) area WHERE lower(trim(area.value)) IN ({list}))"
            )
        } else {
            format!("lower(trim({area_column})) IN ({list})")
        };
        (filter, params)
    };
    let date_field = |names: &[&str], optional: bool| -> Result<Option<String>> {
        let found = match find(&base, names, &["date"]) {
            None if optional => None,
            _ => Some(column(&base, names, &["date"])?),
        };
        Ok(found.map(|c| format!("date:{}:start", c.name)))
    };
    let start = date_field(
        &[
            "Launch Date",
            "Start Date",
            "Fecha de inicio",
            "Inicio",
            "Start",
        ],
        false,
    )?;
    let end = date_field(
        &["End Date", "Fecha de fin", "Fin", "Fecha de cierre", "End"],
        false,
    )?;
    let extension = date_field(&["Extension", "Prórroga", "Extended until"], true)?;
    let closed = date_field(
        &["Cierre", "Actual close", "Closed on", "Cierre real"],
        true,
    )?;
    let fields = [
        ("title", Some(title.name.as_str())),
        ("area", Some(area.name.as_str())),
        ("project", Some(project.name.as_str())),
        ("start", start.as_deref()),
        ("end", end.as_deref()),
        ("extension", extension.as_deref()),
        ("closed", closed.as_deref()),
    ];
    let area_name = |value: &str| -> Option<String> {
        if area.kind == "relation" {
            let id = notion_id(value)?;
            let known = relation_names.iter().find(|(known, _)| *known == id)?;
            Some(known.1.clone()).filter(|name| !name.is_empty())
        } else {
            let known = selection.get(&normalized(value))?;
            Some((*known).to_owned()).filter(|name| !name.is_empty())
        }
    };
    let in_area = |row: &Value| {
        list(&row["area"]).is_ok_and(|values| values.iter().any(|v| area_name(v).is_some()))
    };
    let contracts = rows(read, &base, &fields, &filter, &params, cancel, &in_area).await?;
    let mut names = HashMap::new();
    let related = project.kind == "relation";
    if related && !contracts.is_empty() {
        let column_source = project
            .source
            .as_deref()
            .ok_or_else(|| refused(502, "Notion no indicó la base relacionada con el proyecto"))?;
        let (mut ids, mut seen) = (Vec::new(), HashSet::new());
        for row in &contracts {
            for id in list(&row["project"])?.iter().filter_map(|v| notion_id(v)) {
                if seen.insert(id.clone()) {
                    ids.push(id);
                }
            }
        }
        names = project_names(read, &base, column_source, &ids, cancel).await?;
    }
    let mut result = Vec::with_capacity(contracts.len());
    for row in &contracts {
        let id = notion_id(&coerced(&row["url"])).ok_or_else(ContractError::internal)?;
        let areas: Vec<String> = list(&row["area"])?
            .iter()
            .filter_map(|v| area_name(v))
            .collect();
        require(
            !areas.is_empty(),
            502,
            "Notion devolvió un contrato fuera del área consultada",
        )?;
        // `Array.prototype.sort` orders by UTF-16 units.
        let mut areas: Vec<Vec<u16>> = areas
            .iter()
            .map(|a| a.encode_utf16().collect::<Vec<_>>())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let areas: Vec<String> = areas
            .drain(..)
            .map(|units| String::from_utf16_lossy(&units))
            .collect();
        let named = Some(&row["title"]).filter(|t| truthy_value(t));
        let title = named.map_or_else(|| "Contrato".to_owned(), coerced);
        let contract = json!({
            "id": id,
            "url": format!("https://www.notion.so/{}", flat_id(&id)),
            "title": title,
            "areas": areas,
            "start": day(&row["start"])?,
            "end": day(&row["end"])?,
            "extension": day(&row["extension"])?,
            "closed": day(&row["closed"])?,
        });
        let projects = list(&row["project"])?
            .into_iter()
            .map(|value| {
                if !related {
                    return ProjectRef {
                        id: None,
                        name: value,
                    };
                }
                let id = notion_id(&value);
                let name = id.as_ref().and_then(|id| names.get(id)).cloned();
                ProjectRef {
                    id,
                    name: name.unwrap_or_default(),
                }
            })
            .collect();
        result.push(ContractRow { contract, projects });
    }
    Ok(result)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn the_declarations_of_a_page_are_read() {
        let view = "<view url=\"{{view://ab-1}}\">\n {\"dataSourceUrl\":\"{{collection://c}}\",\"type\":\"table\"} \n</VIEW>";
        let found = complete_table(view, "collection://c").unwrap();
        assert_eq!(found.as_deref(), Some("view://ab-1"));
        let page = "<data-source url=\"{{collection://ab}}\">\n<data-source-state>\u{a0}{} \n</data-source-state></Data-Source>";
        let (url, body) = declared_source(page);
        assert_eq!(url, Some("collection://ab"));
        assert_eq!(declared_state(body.unwrap()), Some("{}"));
    }

    #[test]
    fn a_page_made_to_be_read_again_and_again_is_read_once() {
        let from = Instant::now();
        let open = "<view url=\"view://a\">";
        let spaced = format!("{open}a{}a", " ".repeat(200_000));
        for text in [spaced, open.repeat(20_000)] {
            complete_table(&text, "collection://c").unwrap();
        }
        declared_source(&"<data-source url=\"collection://a\">".repeat(20_000));
        declared_state(&"<data-source-state>".repeat(20_000));
        declared_state(&format!("<data-source-state>a{}a", " ".repeat(200_000)));
        assert!(from.elapsed() < Duration::from_secs(10));
    }
}
