//! Guided setup of Google: what `google_setup_status` lists, the client file and the first source.

use std::fs;
use std::path::Path;

use hub_contracts::error::check;
use hub_contracts::memory::local_path;
use hub_js::JsValue;
use hub_store::{Param, Secret, Transaction};

use crate::connectors::google_auth::{GMAIL_SCOPE, GMAIL_SEND_SCOPE, SCOPES};
use crate::data::{js, list, new_id, object, truthy};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::sql::{json, one};

/// Service of `gcloud services enable`, name and purpose.
const APIS: [(&str, &str, &str); 6] = [
    (
        "calendar-json.googleapis.com",
        "Google Calendar API",
        "Meeting invites, guests and times",
    ),
    (
        "meet.googleapis.com",
        "Google Meet REST API",
        "Conference records, participants, recent transcripts",
    ),
    (
        "drive.googleapis.com",
        "Google Drive API",
        "List docs in configured folders",
    ),
    (
        "docs.googleapis.com",
        "Google Docs API",
        "Read docs and kept transcripts",
    ),
    (
        "people.googleapis.com",
        "People API",
        "Participant emails via contacts and directory",
    ),
    (
        "gmail.googleapis.com",
        "Gmail API",
        "Mail sent and received, Gmail-enabled sources",
    ),
];
const MAX_CLIENT_FILE: u64 = 65_536;

pub fn apis() -> JsValue {
    let api = |(service, name, purpose): (&str, &str, &str)| {
        object([
            ("service", js(service)),
            ("name", js(name)),
            ("purpose", js(purpose)),
        ])
    };
    JsValue::Array(APIS.into_iter().map(api).collect())
}

pub fn setup_scopes() -> JsValue {
    let all = SCOPES.into_iter().chain([GMAIL_SCOPE, GMAIL_SEND_SCOPE]);
    JsValue::Array(all.map(js).collect())
}

/// The OAuth client that Google Cloud downloads.
pub struct ClientFile {
    /// `installed` or `web`.
    pub kind: &'static str,
    pub client_id: String,
    pub client_secret: Option<Secret<String>>,
    pub project_id: Option<String>,
}

impl ClientFile {
    /// What the vault keeps.
    pub fn credential(&self) -> Secret<JsValue> {
        let mut fields = vec![("client_id".into(), js(self.client_id.as_str()))];
        if let Some(secret) = &self.client_secret {
            fields.push(("client_secret".into(), js(secret.expose().as_str())));
        }
        Secret::new(JsValue::Object(fields))
    }
}

fn units(value: &JsValue) -> Option<usize> {
    value.as_str_units().map(|text| text.units().len())
}

/// Reads an absolute `.json` of at most 64 KiB, `{installed}` or `{web}`. The content goes to the
/// vault only.
pub fn read_client_file(input: &str) -> Result<ClientFile> {
    let message = "Indique la ruta absoluta del archivo JSON descargado de Google Cloud (en \
                   Windows, con letra de unidad: C:\\Users\\...)";
    let path = local_path(input, message, cfg!(windows))?;
    let path = Path::new(&path);
    let extension = path.extension().and_then(|extension| extension.to_str());
    let json_file = extension.is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
    check(
        json_file,
        "El archivo del cliente OAuth debe ser un .json",
        422,
    )?;
    let size = fs::metadata(path).map(|info| info.len()).ok();
    let missing = "No se encontró el archivo del cliente OAuth en esa ruta";
    check(size.is_some(), missing, 404)?;
    let sized = size.is_some_and(|size| size > 0 && size <= MAX_CLIENT_FILE);
    let message = "El archivo no tiene el tamaño de un cliente OAuth de Google";
    check(sized, message, 422)?;
    let parsed = fs::read(path)
        .ok()
        .and_then(|bytes| hub_js::parse(&String::from_utf8_lossy(&bytes)).ok());
    check(parsed.is_some(), "El archivo no es un JSON válido", 422)?;
    let parsed = parsed.unwrap_or(JsValue::Null);
    let kind = ["installed", "web"]
        .into_iter()
        .find(|kind| truthy(parsed.get(kind)));
    let message = "El JSON no tiene la forma de un cliente OAuth de Google (falta la clave \
                   installed o web)";
    check(kind.is_some(), message, 422)?;
    let kind = kind.unwrap_or_default();
    let client = parsed.get(kind).unwrap_or(&JsValue::Null);
    let id = client.get("client_id");
    let valid = id
        .and_then(units)
        .is_some_and(|length| (1..=1000).contains(&length));
    check(valid, "El cliente OAuth no tiene client_id", 422)?;
    let secret = client.get("client_secret");
    let valid = secret.is_none_or(|secret| units(secret).is_some_and(|length| length <= 2000));
    check(valid, "El client_secret del archivo no es válido", 422)?;
    let text = |value: Option<&JsValue>| crate::data::string(value);
    let strings = |value: &&JsValue| matches!(value, JsValue::String(_));
    Ok(ClientFile {
        kind,
        client_id: text(id).unwrap_or_default(),
        client_secret: text(secret)
            .filter(|secret| !secret.is_empty())
            .map(Secret::new),
        project_id: text(client.get("project_id").filter(strings)),
    })
}

/// The oldest Google source, created paused when there is none: Calendar, Meet, Gmail and sending
/// to the own account. Returns `{id,config}`.
pub fn ensure_source(sql: &Transaction<'_>) -> Result<JsValue> {
    let query = "SELECT id,config FROM connectors WHERE provider='google' ORDER BY created_at \
                 LIMIT 1";
    if let Some(existing) = one(sql, query, &[])? {
        return json(&existing);
    }
    let config = object([
        ("calendars", JsValue::Array(vec![js("primary")])),
        ("gmail_send_enabled", js(true)),
    ]);
    let created = one(
        sql,
        "INSERT INTO connectors(id,provider,name,config,project_ids,enabled,interval_minutes) \
         VALUES($1,'google','Google',$2,$3,$4,30) RETURNING id,config",
        &[
            new_id().into(),
            Param::Json(config),
            list(Vec::<String>::new()),
            Param::Bool(false),
        ],
    )?;
    created.as_ref().map_or(Ok(JsValue::Null), json)
}

/// Turns on an authorized source and queues its sync, plus the mailbox listing when Gmail was
/// granted. Tells whether the source exists.
pub fn activate_source(
    sql: &Transaction<'_>,
    connector: &str,
    gmail_granted: bool,
) -> Result<bool> {
    let row = one(
        sql,
        "UPDATE connectors SET enabled=1,last_error=NULL,updated_at=now() WHERE id=$1 AND \
         provider='google' RETURNING id,config",
        &[connector.into()],
    )?;
    let Some(row) = row else {
        return Ok(false);
    };
    let payload = || object([("connector_id", js(connector))]);
    enqueue(sql, "sync", payload(), &format!("sync:{connector}"))?;
    let row = json(&row)?;
    let gmail = row
        .get("config")
        .and_then(|config| config.get("gmail_enabled"));
    if gmail != Some(&JsValue::Bool(false)) && gmail_granted {
        enqueue(sql, "gmail", payload(), &format!("gmail:{connector}"))?;
    }
    Ok(true)
}
