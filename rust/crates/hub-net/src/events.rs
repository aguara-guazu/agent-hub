//! Acceptance of a shared event, in the order of the checks of `SharedEvents.receive` of 1.0.1.

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_contracts::schema;
use hub_js::{JsString, JsValue};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::schema::event_schema;
use crate::{BoxValue, MAX_FRAME, NetError, decrypt, digest, validate_payload, verify};

const CLOCK_WINDOW_MS: i64 = 300_000;
const MAX_EVENT_CIPHERTEXT: usize = 48_000_000;
const MESSAGE_LIFETIME_MS: i64 = 30 * 86_400_000;
const CLAIM_LIFETIME_MS: i64 = 600_000;

/// What the caller reads from storage for one event. Duplicates are its own check.
pub struct EventContext<'a> {
    /// Stored document of the policy named by the event, when the project has it.
    pub policy: Option<&'a JsValue>,
    /// Current policy document of the project.
    pub current: &'a JsValue,
    pub current_hash: &'a str,
    /// Identity id of the recovery key of the project genesis.
    pub recovery_id: &'a str,
    /// Project key of the epoch of `policy`.
    pub key: Option<&'a Secret>,
    /// `{policy_hash, policies, exported_at}` of the archive being imported.
    pub archive: Option<&'a JsValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OpenedEvent {
    pub id: String,
    pub project: String,
    pub policy: String,
    pub author: String,
    pub created_at: String,
    pub origin_seq: Option<i64>,
    pub payload: JsValue,
}

fn invalid(message: &str) -> NetError {
    NetError::invalid("shared_event_invalid", message)
}

fn forbidden(message: &str) -> NetError {
    NetError::new(403, "shared_event_forbidden", message)
}

fn require(condition: bool, message: &str) -> Result<(), NetError> {
    condition.then_some(()).ok_or_else(|| invalid(message))
}

fn get<'a>(value: &'a JsValue, key: &str) -> &'a JsValue {
    value.get(key).unwrap_or(&JsValue::Null)
}

fn string(value: &JsValue, key: &str) -> Option<String> {
    get(value, key).as_str_units().and_then(JsString::to_utf8)
}

/// Any text: lone surrogates become U+FFFD, for values only compared against ASCII or parsed.
fn lossy(value: &JsValue, key: &str) -> String {
    match get(value, key).to_serde() {
        Value::String(text) => text,
        _ => String::new(),
    }
}

fn items(value: &JsValue) -> &[JsValue] {
    match value {
        JsValue::Array(items) => items,
        _ => &[],
    }
}

fn number(value: &JsValue) -> f64 {
    match value {
        JsValue::Number(number) => *number,
        _ => f64::NAN,
    }
}

fn truthy(value: &JsValue) -> bool {
    value.as_str_units().is_some() && value.to_serde() != Value::String(String::new())
}

fn time(text: &str) -> Option<i64> {
    hub_js::parse_date(text)
}

fn member<'a>(policy: &'a JsValue, id: &str) -> Option<&'a JsValue> {
    items(get(policy, "members"))
        .iter()
        .find(|member| string(get(member, "identity"), "id").as_deref() == Some(id))
}

/// `active(member, now)`: owners never expire.
fn active(member: Option<&JsValue>, at: i64) -> bool {
    member.is_some_and(|member| {
        !matches!(get(member, "revoked"), JsValue::Bool(true))
            && (string(member, "role").as_deref() == Some("owner")
                || time(&lossy(member, "expires_at")).is_some_and(|expires| expires > at))
    })
}

fn listed(list: &JsValue, value: &str) -> bool {
    items(list)
        .iter()
        .any(|item| item.to_serde().as_str() == Some(value))
}

fn identity(member: &JsValue) -> InterhubPeerIdentity {
    let identity = get(member, "identity");
    InterhubPeerIdentity {
        id: lossy(identity, "id"),
        signing: lossy(identity, "signing"),
        encryption: lossy(identity, "encryption"),
        name: lossy(identity, "name"),
    }
}

fn without(value: &JsValue, names: &[&str]) -> JsValue {
    let JsValue::Object(entries) = value else {
        return value.clone();
    };
    JsValue::Object(
        entries
            .iter()
            .filter(|(key, _)| {
                !names
                    .iter()
                    .any(|name| key.to_utf8().as_deref() == Some(*name))
            })
            .cloned()
            .collect(),
    )
}

/// `['https:', 'http:'].includes(new URL(text).protocol)`; a text `new URL` refuses is a 500, as in 1.0.1.
fn web_url(text: &str, message: &str) -> Result<(), NetError> {
    let refused = || NetError::new(500, "shared_event_url_invalid", "Invalid URL");
    schema::string()
        .url()
        .parse(Some(&Value::String(text.to_owned())))
        .map_err(|_| refused())?;
    let written = text
        .trim_matches(|c: char| c <= ' ')
        .replace(['\t', '\n', '\r'], "");
    if !written.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return Err(refused());
    }
    let scheme = written.split(':').next().unwrap_or_default();
    require(
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"),
        message,
    )
}

/// `Buffer.from(text, 'base64')`: both alphabets, other characters skipped, `=` ends the data.
fn lenient_base64(text: &str) -> Vec<u8> {
    let mut symbols: String = text
        .chars()
        .take_while(|c| *c != '=')
        .filter_map(|c| match c {
            '-' => Some('+'),
            '_' => Some('/'),
            c if c.is_ascii_alphanumeric() || c == '+' || c == '/' => Some(c),
            _ => None,
        })
        .collect();
    if symbols.len() % 4 == 1 {
        symbols.pop();
    }
    // Unused trailing bits are ignored by Node; they are cleared so the strict decoder accepts them.
    if !symbols.len().is_multiple_of(4) {
        const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        if let Some(last) = symbols.pop() {
            let mask = if symbols.len() % 4 == 1 { 0x30 } else { 0x3c };
            let index = ALPHABET.find(last).unwrap_or_default() & mask;
            symbols.push(ALPHABET.as_bytes()[index] as char);
        }
    }
    STANDARD_NO_PAD.decode(symbols).unwrap_or_default()
}

fn check_publication(payload: &JsValue) -> Result<(), NetError> {
    let fragments = items(get(payload, "fragments")).len();
    require(
        lossy(payload, "source_kind") == "event" || fragments > 0,
        "La publicación no tiene contenido",
    )?;
    require(
        items(get(payload, "facts")).iter().all(|fact| {
            let evidence = items(get(fact, "evidence"));
            !evidence.is_empty() && evidence.iter().all(|i| number(i) < fragments as f64)
        }),
        "Evidencia fuera de la fuente",
    )?;
    if truthy(get(payload, "url")) {
        web_url(&lossy(payload, "url"), "URL de fuente inválida")?;
    }
    if truthy(get(payload, "occurred_at")) {
        schema::string()
            .datetime(true)
            .parse(Some(&get(payload, "occurred_at").to_serde()))
            .map_err(|failure| {
                let error = hub_contracts::ContractError::from(failure);
                NetError::new(error.status, "shared_event_invalid", error.message)
            })?;
    }
    let attachment = get(payload, "attachment");
    if !matches!(attachment, JsValue::Null) {
        let bytes = lenient_base64(&lossy(attachment, "data_base64"));
        require(
            bytes.len() as f64 == number(get(attachment, "size"))
                && hex::encode(Sha256::digest(&bytes)) == lossy(attachment, "sha256"),
            "Adjunto alterado",
        )?;
    }
    Ok(())
}

fn check_collection(value: &JsValue) -> Result<(), NetError> {
    let fields = items(get(value, "fields"));
    let rows = items(get(value, "rows"));
    require(
        fields.iter().all(|field| lossy(field, "type") != "entity"),
        "Referencias locales no transferibles",
    )?;
    let mut keys: Vec<&[u16]> = rows
        .iter()
        .filter_map(|row| get(row, "key").as_str_units().map(JsString::units))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    require(keys.len() == rows.len(), "Filas repetidas")?;
    for row in rows {
        let values = get(row, "values");
        if let JsValue::Object(entries) = values {
            require(
                entries.iter().all(|(key, _)| {
                    fields
                        .iter()
                        .any(|field| get(field, "key").as_str_units() == Some(key))
                }),
                "Campo desconocido",
            )?;
        }
        for field in fields {
            let found = values.get(&lossy(field, "key"));
            let empty = match found {
                None | Some(JsValue::Null) => true,
                Some(item) => item.to_serde() == Value::String(String::new()),
            };
            let Some(item) = found.filter(|_| !empty) else {
                require(
                    !matches!(get(field, "required"), JsValue::Bool(true)),
                    "Falta un campo requerido",
                )?;
                continue;
            };
            let kind = lossy(field, "type");
            let typed = match kind.as_str() {
                "text" => item.as_str_units().is_some(),
                "number" => matches!(item, JsValue::Number(_)),
                "boolean" => matches!(item, JsValue::Bool(_)),
                _ => true,
            };
            require(typed, "Tipo de campo inválido")?;
            let format = match kind.as_str() {
                "date" => Some(schema::string().date()),
                "datetime" => Some(schema::string().datetime(true)),
                _ => None,
            };
            if let Some(format) = format {
                format.parse(Some(&item.to_serde())).map_err(|failure| {
                    let error = hub_contracts::ContractError::from(failure);
                    NetError::new(error.status, "shared_event_invalid", error.message)
                })?;
            }
        }
    }
    Ok(())
}

fn check_payload(payload: &JsValue, created: i64, policy: &JsValue) -> Result<(), NetError> {
    let expires = || time(&lossy(payload, "expires_at")).unwrap_or(i64::MAX);
    match lossy(payload, "kind").as_str() {
        "publication" => check_publication(payload),
        "object" => {
            let value = get(payload, "value");
            match lossy(value, "kind").as_str() {
                "task" if truthy(get(value, "external_url")) => {
                    web_url(&lossy(value, "external_url"), "URL de tarea inválida")
                }
                "collection" => check_collection(value),
                _ => Ok(()),
            }
        }
        "message" => {
            let duration = expires().saturating_sub(created);
            require(
                duration > 0 && duration <= MESSAGE_LIFETIME_MS,
                "Vencimiento de mensaje inválido",
            )?;
            let private = truthy(get(payload, "to_member"));
            require(
                !truthy(get(payload, "to_agent")) || private,
                "Un agente privado necesita destinatario",
            )?;
            let sealed = |key| !matches!(get(payload, key), JsValue::Null);
            require(
                private == sealed("private_body") && private == sealed("sender_body"),
                "Cifrado privado inválido",
            )?;
            require(
                !private || member(policy, &lossy(payload, "to_member")).is_some(),
                "Destinatario ajeno al proyecto",
            )
        }
        "claim" => require(
            expires() <= created.saturating_add(CLAIM_LIFETIME_MS),
            "Reserva demasiado larga",
        ),
        _ => Ok(()),
    }
}

/// Checks an event, decrypts it and returns its payload as it is stored.
pub fn open_shared_event(
    value: &JsValue,
    wire_bytes: usize,
    context: &EventContext<'_>,
    now_ms: i64,
) -> Result<OpenedEvent, NetError> {
    let too_large = || {
        NetError::new(
            413,
            "shared_event_too_large",
            "El aporte supera el límite de transferencia",
        )
    };
    if wire_bytes > MAX_FRAME {
        return Err(too_large());
    }
    event_schema()
        .parse(Some(&value.to_serde()))
        .map_err(|failure| {
            let error = hub_contracts::ContractError::from(failure);
            NetError::new(error.status, "shared_event_invalid", error.message)
        })?;
    let body = get(value, "body");
    let ciphertext = lossy(body, "ciphertext");
    require(
        ciphertext.len() <= MAX_EVENT_CIPHERTEXT,
        "El aporte supera el límite de transferencia",
    )?;
    let unsigned = without(value, &["id", "signature"]);
    let id = lossy(value, "id");
    require(digest(&unsigned) == id, "Evento alterado")?;
    let policy = context.policy.ok_or_else(|| {
        NetError::new(
            409,
            "shared_policy_missing",
            "Falta la política que autoriza este aporte",
        )
    })?;
    let author_id = lossy(value, "author");
    let created_at = lossy(value, "created_at");
    let created = time(&created_at).ok_or_else(|| invalid("Fecha de aporte inválida"))?;
    let author = member(policy, &author_id)
        .filter(|author| active(Some(author), created))
        .ok_or_else(|| forbidden("El autor no tenía acceso al publicar"))?;
    require(
        time(&lossy(policy, "created_at")).is_some_and(|since| created >= since)
            && created <= now_ms.saturating_add(CLOCK_WINDOW_MS),
        "Fecha de aporte inválida",
    )?;
    if !verify(&unsigned, &lossy(value, "signature"), &identity(author)) {
        return Err(forbidden("Firma de aporte inválida"));
    }
    let current_author = member(context.current, &author_id);
    let confirmed = listed(get(context.current, "history"), &id);
    // A backup keeps what an administrator had checkpointed under the policy it was taken with.
    let archived = context.archive.is_some_and(|archive| {
        let taken = lossy(archive, "policy_hash");
        listed(get(archive, "policies"), &lossy(value, "policy"))
            && time(&lossy(archive, "exported_at")).is_some_and(|exported| created <= exported)
            && (context.current_hash == taken
                || lossy(context.current, "issuer") == context.recovery_id
                    && lossy(context.current, "parent") == taken)
    });
    if !(active(current_author, now_ms) || confirmed || archived) {
        return Err(forbidden(
            "Aporte no confirmado de un miembro vencido o revocado",
        ));
    }
    let key = context
        .key
        .ok_or_else(|| NetError::new(500, "shared_key_missing", "Falta la clave del proyecto"))?;
    let header = without(&unsigned, &["body"]);
    let decrypted = decrypt(
        &BoxValue {
            nonce: lossy(body, "nonce"),
            ciphertext,
            tag: lossy(body, "tag"),
        },
        key,
        &format!("event:{}", digest(&header)),
    )?;
    let payload = validate_payload(&decrypted)?;
    let receipt = lossy(&payload, "kind") == "receipt";
    if string(author, "role").as_deref() == Some("reader") && !receipt {
        return Err(forbidden("El autor no puede aportar"));
    }
    let reads_only = current_author
        .and_then(|member| string(member, "role"))
        .as_deref()
        == Some("reader");
    if !(receipt || !reads_only || confirmed || archived) {
        return Err(forbidden("El autor ya no tiene permiso de escritura"));
    }
    check_payload(&payload, created, policy)?;
    let origin_seq = match value.get("origin_seq") {
        Some(JsValue::Number(number)) => Some(*number as i64),
        _ => None,
    };
    Ok(OpenedEvent {
        id,
        project: lossy(value, "project"),
        policy: lossy(value, "policy"),
        author: author_id,
        created_at,
        origin_seq,
        payload,
    })
}
