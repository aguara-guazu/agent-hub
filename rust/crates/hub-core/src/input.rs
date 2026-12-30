//! What the routes read of a request.

use hub_contracts::ContractError;
use hub_contracts::catalog::CATALOG_RESTORE_WINDOW_MS;
use hub_contracts::memory::trimmed;
use hub_js::{JsString, JsValue};
use hub_memory::Request;
use hub_memory::data::{Data, js, object, string};
use hub_memory::error::Result;
use regress::Regex;
use std::sync::LazyLock;

pub fn refuse<T>(status: u16, message: impl Into<String>) -> Result<T> {
    Err(ContractError::new(status, message).into())
}

pub fn invalid<T>(message: impl Into<String>) -> Result<T> {
    refuse(422, message)
}

/// The body, that must be an object.
pub fn body(request: &Request) -> Result<Data> {
    match &request.body {
        Some(value @ JsValue::Object(_)) => Ok(Data::new(Some(value))),
        _ => invalid("el cuerpo debe ser un objeto JSON"),
    }
}

/// The parameters after the `?`; one given twice is not a text.
pub fn query(request: &Request, name: &str) -> Option<String> {
    string(request.query.get(name)).filter(|value| !value.is_empty())
}

/// How many rows were asked for, between 1 and 500.
pub fn limit(request: &Request) -> u32 {
    let asked = query(request, "limit").and_then(|text| integer(&text));
    let asked = asked.filter(|limit| *limit != 0).unwrap_or(100);
    u32::try_from(asked.clamp(1, 500)).unwrap_or(100)
}

/// `Number.parseInt(text, 10)`
pub fn integer(text: &str) -> Option<i64> {
    let text = trimmed(text);
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit());
    let digits = &digits[..end.unwrap_or(digits.len())];
    if digits.is_empty() {
        return None;
    }
    Some(sign * digits.parse().unwrap_or(i64::MAX))
}

pub fn only(data: &Data, allowed: &[&str]) -> Result<()> {
    let JsValue::Object(entries) = data.value() else {
        return Ok(());
    };
    let unknown = entries
        .iter()
        .map(|(key, _)| key.to_string_lossy())
        .find(|key| !allowed.contains(&key.as_str()));
    match unknown {
        Some(key) => invalid(format!("campo desconocido: {key}")),
        None => Ok(()),
    }
}

pub fn required(data: &Data, name: &str) -> Result<String> {
    match data.string(name).filter(|value| !value.is_empty()) {
        Some(value) => Ok(value),
        None => invalid(format!("falta el campo {name}")),
    }
}

/// `None` when it is absent or null.
pub fn maybe(data: &Data, name: &str) -> Result<Option<String>> {
    match data.some(name) {
        None => Ok(None),
        Some(value) => match string(Some(value)) {
            Some(value) => Ok(Some(value)),
            None => invalid(format!("el campo {name} debe ser texto")),
        },
    }
}

pub fn optional(data: &Data, name: &str) -> Result<String> {
    Ok(maybe(data, name)?.unwrap_or_default())
}

pub fn flag(data: &Data, name: &str) -> Option<bool> {
    match data.get(name) {
        Some(JsValue::Bool(flag)) => Some(*flag),
        _ => None,
    }
}

fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern.as_ref().is_some_and(|re| re.find(text).is_some())
}

macro_rules! patterns {
    ($($name:ident = $pattern:literal;)+) => {
        $(static $name: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new($pattern).ok());)+
    };
}

patterns! {
    EMAIL = r"^[^@\s]+@[^@\s]+\.[^@\s]+$";
    SLUG = r"^[a-z0-9][a-z0-9_-]{0,63}$";
    CATALOG_SLUG = r"^[a-z][a-z0-9_-]{1,47}$";
    SECRET_REF = r"^[a-z][a-z0-9+.-]*:\/\/.+$";
}

pub fn email(value: &str) -> Result<String> {
    let email = hub_js::lower(trimmed(value)).into_owned();
    if !matches(&EMAIL, &email) {
        return invalid("el email no tiene un formato valido");
    }
    Ok(email)
}

pub fn slug(value: &str) -> Result<String> {
    let slug = hub_js::lower(trimmed(value)).into_owned();
    if !matches(&SLUG, &slug) {
        return invalid(
            "el slug admite minusculas, digitos, guion y guion bajo, y empieza con letra o digito",
        );
    }
    Ok(slug)
}

pub fn catalog_slug(value: &str) -> Result<()> {
    if !matches(&CATALOG_SLUG, value) {
        return invalid(
            "el slug del catalogo debe empezar con letra, usar [a-z0-9_-] y tener 2..48 caracteres",
        );
    }
    Ok(())
}

/// Every value has to name a secret, not to be one. The message never repeats it.
pub fn secret_refs(refs: &JsValue) -> Result<JsValue> {
    const SCHEMES: [&str; 3] = ["env", "file", "keychain"];
    let JsValue::Object(entries) = refs else {
        return invalid("secret_refs debe ser un objeto");
    };
    let clean = |(name, value): &(JsString, JsValue)| {
        let text = hub_memory::data::to_text(value);
        let text = trimmed(&text);
        let label = hub_js::stringify(&JsValue::String(name.clone()));
        if !matches(&SECRET_REF, text) {
            return invalid(format!(
                "secret_refs[{label}] no es una referencia: tiene que ser <backend>://<ruta>, por \
                 ejemplo keychain://agenthub/mi-token. Aca va el NOMBRE de un secreto, nunca su \
                 valor."
            ));
        }
        let scheme = text.split("://").next().unwrap_or_default();
        if !SCHEMES.contains(&scheme) {
            let scheme = hub_js::stringify(&js(scheme));
            return invalid(format!(
                "secret_refs[{label}] usa el esquema {scheme}, que el daemon no resuelve. \
                 Disponibles: {}.",
                SCHEMES.join(", ")
            ));
        }
        Ok((name.clone(), js(text)))
    };
    Ok(JsValue::Object(
        entries.iter().map(clean).collect::<Result<_>>()?,
    ))
}

/// Whether what was deleted at that instant can still be brought back.
pub fn restorable(deleted_at: &str) -> bool {
    let now = hub_js::parse_date(&hub_contracts::core::now_iso());
    let (Some(at), Some(now)) = (hub_js::parse_date(deleted_at), now) else {
        return false;
    };
    now - at <= CATALOG_RESTORE_WINDOW_MS as i64
}

/// What a refusal answers.
pub fn refusal(error: &ContractError) -> JsValue {
    let mut answer = Data::new(Some(&object([("detail", js(error.message.as_str()))])));
    let details = [
        ("code", &error.code),
        ("field", &error.field),
        ("reason", &error.reason),
    ];
    for (name, detail) in details {
        if let Some(detail) = detail.as_deref().filter(|detail| !detail.is_empty()) {
            answer.set(name, detail);
        }
    }
    answer.into_value()
}
