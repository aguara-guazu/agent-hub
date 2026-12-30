//! Reads the report of what a client loads outside the hub. A field too many or too long refuses
//! the whole report.

use std::sync::LazyLock;

use hub_contracts::catalog::{UNMANAGED_MAX_ITEMS, UNMANAGED_MAX_NAME, UNMANAGED_MAX_PATH};
use hub_js::{JsValue, utf16_len};
use hub_memory::data::{Data, js, object};
use hub_memory::error::Result;
use regress::Regex;

use crate::input::{flag, invalid};
use crate::views;

/// The codes of the daemon. Any other text could carry a line of the file of the client.
static REASON: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:toml|json)_parse_error(?:: fila \d+, columna \d+)?|parse_error|read_error(?:: E[A-Z]+)?)$",
    )
    .ok()
});

fn bad<T>(detail: String) -> Result<T> {
    invalid(format!("unmanaged: {detail}"))
}

fn text(data: &Data, name: &str, field: &str, max: usize) -> Result<String> {
    let value = data.string(name).unwrap_or_default();
    if value.is_empty() || utf16_len(&value) > max {
        return bad(format!("{field} debe ser texto de 1 a {max} caracteres"));
    }
    Ok(value)
}

fn list(report: &Data, field: &str, keys: &[&str]) -> Result<Vec<Data>> {
    let items = match report.get(field) {
        None => return Ok(Vec::new()),
        Some(JsValue::Array(items)) if items.len() <= UNMANAGED_MAX_ITEMS => items,
        Some(_) => &vec![JsValue::Null],
    };
    let mut found = Vec::new();
    for item in items {
        let JsValue::Object(entries) = item else {
            let max = UNMANAGED_MAX_ITEMS;
            return bad(format!("{field} debe ser una lista de hasta {max} objetos"));
        };
        let names = entries.iter().map(|(name, _)| name.to_string_lossy());
        if let Some(name) = names
            .into_iter()
            .find(|name| !keys.contains(&name.as_str()))
        {
            return bad(format!("{field}[]: campo desconocido: {name}"));
        }
        found.push(Data::new(Some(item)));
    }
    Ok(found)
}

pub fn read(report: &JsValue) -> Result<JsValue> {
    const KEYS: [&str; 5] = ["checked_at", "servers", "skills", "errors", "truncated"];
    let JsValue::Object(entries) = report else {
        return bad("debe ser un objeto".to_owned());
    };
    let mut names = entries.iter().map(|(name, _)| name.to_string_lossy());
    if let Some(name) = names.find(|name| !KEYS.contains(&name.as_str())) {
        return bad(format!("campo desconocido: {name}"));
    }
    let report = Data::new(Some(report));
    let checked_at = hub_js::parse_date(&text(&report, "checked_at", "checked_at", 40)?);
    let Some(checked_at) = checked_at.and_then(hub_js::iso_string) else {
        return bad("checked_at no es una fecha ISO".to_owned());
    };
    let truncated = flag(&report, "truncated");
    if report.get("truncated").is_some() && truncated.is_none() {
        return bad("truncated debe ser booleano".to_owned());
    }
    let path = |item: &Data, field: &str| text(item, "path", field, UNMANAGED_MAX_PATH).map(js);
    let servers = list(&report, "servers", &["name", "path"])?;
    let servers = servers.iter().map(|item| {
        let name = text(item, "name", "servers[].name", UNMANAGED_MAX_NAME)?;
        let path = path(item, "servers[].path")?;
        Ok(object([("name", js(name)), ("path", path)]))
    });
    let servers = servers.collect::<Result<Vec<_>>>()?;
    let skills = list(&report, "skills", &["slug", "path", "linked"])?;
    let skills = skills.iter().map(|item| {
        let Some(linked) = flag(item, "linked") else {
            return bad("skills[].linked debe ser booleano".to_owned());
        };
        let slug = text(item, "slug", "skills[].slug", UNMANAGED_MAX_NAME)?;
        let path = path(item, "skills[].path")?;
        Ok(object([
            ("slug", js(slug)),
            ("path", path),
            ("linked", js(linked)),
        ]))
    });
    let skills = skills.collect::<Result<Vec<_>>>()?;
    let errors = list(&report, "errors", &["path", "reason"])?;
    let errors = errors.iter().map(|item| {
        let reason = text(item, "reason", "errors[].reason", 300)?;
        let known = REASON.as_ref().is_some_and(|re| re.find(&reason).is_some());
        let reason = if known {
            reason.as_str()
        } else {
            "unknown_error"
        };
        Ok(object([
            ("path", path(item, "errors[].path")?),
            ("reason", js(reason)),
        ]))
    });
    let errors = errors.collect::<Result<Vec<_>>>()?;
    if servers.len() + skills.len() > UNMANAGED_MAX_ITEMS {
        let max = UNMANAGED_MAX_ITEMS;
        return bad(format!("servers y skills suman más de {max}"));
    }
    Ok(object([
        ("checked_at", js(checked_at)),
        ("servers", views::list(servers)),
        ("skills", views::list(skills)),
        ("errors", views::list(errors)),
        ("truncated", js(truncated == Some(true))),
    ]))
}
