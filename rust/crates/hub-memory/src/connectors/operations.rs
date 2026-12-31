//! The tools of the connected sources.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::{CONNECTOR_INPUT, INSTANT, id};
use hub_contracts::schema::{Schema, array, boolean, object, string, union};
use hub_js::JsValue;
use hub_store::{Param, Secret, Transaction};
use serde_json::{Value, json};
use url::Url;

use crate::connectors::gmail::{OMITTED_SHOWN, omitted_key};
use crate::connectors::google_auth::{self, GMAIL_SCOPE, GMAIL_SEND_SCOPE};
use crate::connectors::values::items;
use crate::connectors::{Connections, google_setup};
use crate::data::{
    Data, canonical, js, new_id, object as value, string as string_of, to_text, truthy,
};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::module::{Call, Operation};
use crate::projects::entities::check_projects;
use crate::sql::{json as row_json, jsons, one, write};

fn since_before_until(input: &Value) -> Result<bool, &'static str> {
    let given = |key: &str| input[key].as_str().is_some_and(|text| !text.is_empty());
    Ok(!given("until") || given("since"))
}

static NOTHING: LazyLock<Schema> = LazyLock::new(|| object(vec![]).strict());
static ONLY_ID: LazyLock<Schema> = LazyLock::new(|| object(vec![("id", id())]).strict());
static SAVE: LazyLock<Schema> = LazyLock::new(|| {
    CONNECTOR_INPUT
        .clone()
        .extend(vec![("id", id().optional())])
});
static SYNC: LazyLock<Schema> = LazyLock::new(|| {
    let moment = || union(vec![INSTANT.clone(), string().date()]).optional();
    object(vec![("id", id()), ("since", moment()), ("until", moment())])
        .strict()
        .refine_with(since_before_until, "until requiere since")
});
static CLIENT_FILE: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("path", string().min(1).max(4000))]).strict());

pub(super) const OPERATIONS: &[Operation] = &[
    Operation::read("list_connectors").input(&NOTHING),
    Operation::write("save_connector").input(&SAVE).wakes_jobs(),
    Operation::write("sync_connector").input(&SYNC).wakes_jobs(),
    Operation::write("sync_sources")
        .input(&NOTHING)
        .wakes_jobs(),
    Operation::write("repair_google")
        .input(&ONLY_ID)
        .wakes_jobs(),
    Operation::read("google_setup_status").input(&NOTHING),
    Operation::write("import_google_client").input(&CLIENT_FILE),
    Operation::write("connect_google").input(&ONLY_ID),
];

/// Keys of `config` that each provider accepts.
fn config_keys(provider: &str) -> &'static [&'static str] {
    match provider {
        "google" => &[
            "calendars",
            "calendar_enabled",
            "meet_enabled",
            "gmail_enabled",
            "gmail_send_enabled",
            "document_ids",
            "folder_ids",
        ],
        "notion" => &["page_ids"],
        "slack" => &["channel_ids", "since"],
        "jira" => &["site_url", "jql"],
        _ => &[],
    }
}

fn validate_config(provider: &str, config: &Value) -> Result<()> {
    static LIST: LazyLock<Schema> = LazyLock::new(|| array(string().min(1).max(500)).max(100));
    static FLAG: LazyLock<Schema> = LazyLock::new(boolean);
    static JQL: LazyLock<Schema> = LazyLock::new(|| string().min(1).max(4000));
    let empty = serde_json::Map::new();
    let fields = config.as_object().unwrap_or(&empty);
    let known = fields
        .keys()
        .all(|key| config_keys(provider).contains(&key.as_str()));
    let message = "Configuración desconocida. Las credenciales se guardan por separado";
    check(known, message, 422)?;
    let checked = |keys: &[&str], schema: &Schema| -> Result<()> {
        for value in keys.iter().filter_map(|key| fields.get(*key)) {
            schema.parse(Some(value))?;
        }
        Ok(())
    };
    checked(
        &[
            "calendars",
            "document_ids",
            "folder_ids",
            "page_ids",
            "channel_ids",
        ],
        &LIST,
    )?;
    if let Some(since) = fields.get("since")
        && truthy(Some(&JsValue::from(since)))
    {
        INSTANT.parse(Some(since))?;
    }
    checked(
        &[
            "calendar_enabled",
            "meet_enabled",
            "gmail_enabled",
            "gmail_send_enabled",
        ],
        &FLAG,
    )?;
    let flag = |key: &str| fields.get(key).and_then(Value::as_bool);
    let send_without_read =
        flag("gmail_send_enabled") == Some(true) && flag("gmail_enabled") == Some(false);
    let message = "El envío por Gmail requiere mantener activada la lectura de Gmail: las \
                   respuestas se leen desde ahí";
    check(!send_without_read, message, 422)?;
    if provider == "jira" {
        let site = fields.get("site_url").filter(|site| !site.is_null());
        let site = site.map(|site| to_text(&JsValue::from(site)));
        let url = Url::parse(&site.unwrap_or_default());
        // An unparsable URL is an exception of 1.0.3, not a validation issue.
        let url = url.map_err(|_| ContractError::internal())?;
        let cloud = url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| host.ends_with(".atlassian.net"))
            && url.username().is_empty()
            && url.password().is_none();
        check(cloud, "Se requiere un sitio de Jira Cloud", 422)?;
        JQL.parse(fields.get("jql"))?;
    }
    Ok(())
}

fn save(sql: &Transaction<'_>, input: &Value, sent: Option<&JsValue>) -> Result<JsValue> {
    let id = input["id"].as_str();
    let provider = input["provider"].as_str().unwrap_or_default();
    let current = match id {
        Some(id) => one(
            sql,
            "SELECT provider,name,config,project_ids,enabled,interval_minutes FROM connectors \
             WHERE id=$1",
            &[id.into()],
        )?
        .map(|row| row_json(&row))
        .transpose()?,
        None => None,
    };
    if id.is_some() {
        let same = current
            .as_ref()
            .is_some_and(|current| string_of(current.get("provider")).as_deref() == Some(provider));
        check(same, "Conector inexistente o proveedor distinto", 404)?;
    }
    // An omitted field keeps the stored value; the defaults of the schema are for a new source.
    let keep = |key: &str| match &current {
        Some(current) if sent.and_then(|sent| sent.get(key)).is_none() => {
            current.get(key).map(JsValue::to_serde).unwrap_or_default()
        }
        _ => input[key].clone(),
    };
    let mut config = keep("config");
    if !config.is_object() {
        config = json!({});
    }
    let project_ids: Vec<String> = serde_json::from_value(keep("project_ids")).unwrap_or_default();
    let enabled = keep("enabled");
    let enabled = enabled.as_bool().unwrap_or(enabled.as_f64() == Some(1.0));
    let interval = keep("interval_minutes").as_f64().unwrap_or(30.0);
    // Google covers a fixed window; older periods are imported with `sync_connector`.
    if provider == "google"
        && let Some(config) = config.as_object_mut()
    {
        config.shift_remove("since");
    }
    validate_config(provider, &config)?;
    check_projects(sql, &project_ids, true)?;
    let config = JsValue::from(&config);
    let same_config = current
        .as_ref()
        .and_then(|current| current.get("config"))
        .is_some_and(|stored| canonical(stored) == canonical(&config));
    let saved = one(
        sql,
        "INSERT INTO connectors(id,provider,name,config,project_ids,enabled,interval_minutes) \
         VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(id) DO UPDATE SET \
         name=excluded.name,config=excluded.config,project_ids=excluded.project_ids,\
         enabled=excluded.enabled,interval_minutes=excluded.interval_minutes,\
         cursor=CASE WHEN $8 THEN connectors.cursor ELSE '{}' END,updated_at=now() RETURNING *",
        &[
            id.map_or_else(new_id, str::to_owned).into(),
            provider.into(),
            input["name"].as_str().into(),
            Param::Json(config),
            crate::data::list(&project_ids),
            Param::Bool(enabled),
            Param::Number(interval),
            Param::Bool(same_config),
        ],
    )?;
    saved.as_ref().map_or(Ok(JsValue::Null), row_json)
}

fn payload(connector: &str) -> JsValue {
    value([("connector_id", js(connector))])
}

fn gmail_on(config: Option<&JsValue>) -> bool {
    config.and_then(|config| config.get("gmail_enabled")) != Some(&JsValue::Bool(false))
}

impl Connections {
    /// The mailbox of a source is polled apart, once Gmail was granted.
    fn queue_gmail(&self, sql: &Transaction<'_>, connector: &JsValue) -> Result<()> {
        let id = string_of(connector.get("id")).unwrap_or_default();
        if string_of(connector.get("provider")).as_deref() == Some("google")
            && gmail_on(connector.get("config"))
            && self.google.granted(&id, GMAIL_SCOPE)?
        {
            enqueue(sql, "gmail", payload(&id), &format!("gmail:{id}"))?;
        }
        Ok(())
    }

    /// `gmail_authorized` and `gmail_send_authorized` of a listed source.
    fn grants(&self, row: &mut Data) -> Result<()> {
        let id = row.string("id").unwrap_or_default();
        let config = Data::new(row.get("config"));
        if gmail_on(Some(config.value())) {
            row.set("gmail_authorized", self.google.granted(&id, GMAIL_SCOPE)?);
        }
        if config.get("gmail_send_enabled") == Some(&JsValue::Bool(true)) {
            let granted = self.google.granted(&id, GMAIL_SEND_SCOPE)?;
            row.set("gmail_send_authorized", granted);
        }
        Ok(())
    }

    async fn list(&self) -> Result<JsValue> {
        // `mailbox` is the address Gmail reported on a sync; until then there is none to show.
        let query = "SELECT id,provider,name,config,project_ids,enabled,interval_minutes,\
                     last_success_at,last_error,created_at,\
                     json_extract(cursor,'$.gmail.mailbox') AS mailbox FROM connectors ORDER BY \
                     created_at";
        let rows = self.store.read(move |sql| jsons(&sql.query(query, &[])?));
        let JsValue::Array(rows) = rows.await? else {
            return Err(ContractError::internal().into());
        };
        let mut listed = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut row = Data::new(Some(row));
            let mailbox = row.remove("mailbox");
            if row.string("provider").as_deref() == Some("google") {
                let account = mailbox.filter(|mailbox| {
                    matches!(mailbox, JsValue::String(_)) && truthy(Some(mailbox))
                });
                row.put("account_email".into(), account.unwrap_or(JsValue::Null));
                self.grants(&mut row)?;
                self.omitted_mail(&mut row).await?;
            }
            listed.push(row.into_value());
        }
        Ok(JsValue::Array(listed))
    }

    /// Adds the mails Gmail's import left out, when there are any.
    async fn omitted_mail(&self, row: &mut Data) -> Result<()> {
        let key = omitted_key(&row.string("id").unwrap_or_default());
        let omitted = self.store.read(move |sql| {
            jsons(&sql.query("SELECT value FROM settings WHERE key=$1", &[key.into()])?)
        });
        if let Some(omitted) = items(Some(&omitted.await?)).first() {
            let mut mails = items(omitted.get("value"));
            mails.drain(..mails.len().saturating_sub(OMITTED_SHOWN));
            row.put("gmail_omitted".into(), JsValue::Array(mails));
        }
        Ok(())
    }

    async fn sync_all(&self) -> Result<JsValue> {
        let module = self.clone();
        let queued = write(&self.store.context.db, move |sql| {
            let rows = sql.query(
                "SELECT id,name,provider,config FROM connectors WHERE enabled=true ORDER BY \
                 created_at",
                &[],
            )?;
            // The person asked to look now: a sync waiting out a backoff is brought forward.
            sql.query(
                "UPDATE jobs SET available_at=now(),updated_at=now() WHERE kind IN \
                 ('sync','gmail') AND state IN ('queued','waiting') AND available_at>now()",
                &[],
            )?;
            let mut connectors = Vec::with_capacity(rows.len());
            for row in &rows {
                let mut connector = Data::new(Some(&row_json(row)?));
                let id = connector.string("id").unwrap_or_default();
                enqueue(sql, "sync", payload(&id), &format!("sync:{id}"))?;
                module.queue_gmail(sql, connector.value())?;
                connector.remove("config");
                connectors.push(connector.into_value());
            }
            Ok(connectors)
        })
        .await?;
        if !queued.is_empty() {
            self.store.changed();
        }
        Ok(value([
            ("queued", js(queued.len())),
            ("connectors", JsValue::Array(queued)),
        ]))
    }

    /// `sync_connector` and `repair_google`.
    async fn sync_one(&self, input: Value, repair: bool) -> Result<JsValue> {
        let module = self.clone();
        let now = self.store.context.clock.now_ms();
        let job = write(&self.store.context.db, move |sql| {
            let id = input["id"].as_str().unwrap_or_default();
            let query = "SELECT id,enabled,provider,config FROM connectors WHERE id=$1";
            let connector = one(sql, query, &[id.into()])?;
            check(connector.is_some(), "Conector inexistente", 404)?;
            let connector = connector
                .map(|row| row_json(&row))
                .transpose()?
                .unwrap_or(JsValue::Null);
            let enabled = truthy(connector.get("enabled"));
            check(enabled, "Activá el conector antes de sincronizar", 409)?;
            let google = string_of(connector.get("provider")).as_deref() == Some("google");
            let job = if repair {
                check(google, "Esta reparación requiere una fuente Google", 422)?;
                let key = format!("google-repair:{id}");
                enqueue(sql, "google_repair", payload(id), &key)?
            } else if let Some(since) = input["since"].as_str() {
                let message =
                    "La sincronización de un período sólo está disponible para fuentes Google";
                check(google, message, 422)?;
                let bound = |text: &str| match text.len() {
                    10 => format!("{text}T00:00:00Z"),
                    _ => text.to_owned(),
                };
                let since = bound(since);
                let until = match input["until"].as_str() {
                    Some(until) => bound(until),
                    None => hub_js::iso_string(now).unwrap_or_default(),
                };
                let order = hub_js::parse_date(&since).zip(hub_js::parse_date(&until));
                let message = "La fecha de inicio debe ser anterior al final del período";
                check(
                    order.is_some_and(|(since, until)| since < until),
                    message,
                    422,
                )?;
                let range = value([
                    ("connector_id", js(id)),
                    ("since", js(since.as_str())),
                    ("until", js(until.as_str())),
                ]);
                let key = format!("sync-range:{id}:{since}:{until}");
                enqueue(sql, "sync", range, &key)?
            } else {
                module.queue_gmail(sql, &connector)?;
                enqueue(sql, "sync", payload(id), &format!("sync:{id}"))?
            };
            row_json(&job)
        })
        .await?;
        self.store.changed();
        Ok(job)
    }

    async fn status(&self) -> Result<JsValue> {
        let client = self.google.credential("google-client")?;
        let client = client.as_ref().map(Secret::expose);
        let query = "SELECT id,name,enabled,config,project_ids,last_success_at,last_error FROM \
                     connectors WHERE provider='google' ORDER BY created_at";
        let rows = self.store.read(move |sql| jsons(&sql.query(query, &[])?));
        let JsValue::Array(rows) = rows.await? else {
            return Err(ContractError::internal().into());
        };
        let mut connectors = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut row = Data::new(Some(row));
            let tokens = self
                .google
                .credential(&row.string("id").unwrap_or_default())?;
            let connected = tokens
                .as_ref()
                .is_some_and(|tokens| truthy(tokens.expose().get("refresh_token")));
            row.set("connected", connected);
            self.grants(&mut row)?;
            connectors.push(row.into_value());
        }
        let field = |key: &str| client.and_then(|client| client.get(key));
        Ok(value([
            ("client_configured", js(truthy(field("client_id")))),
            (
                "client_id",
                field("client_id").cloned().unwrap_or(JsValue::Null),
            ),
            ("client_has_secret", js(truthy(field("client_secret")))),
            ("redirect_url", js(self.google.redirect_url())),
            ("apis", google_setup::apis()),
            ("scopes", google_setup::setup_scopes()),
            ("connectors", JsValue::Array(connectors)),
        ]))
    }

    /// The first Google source and the URL that authorizes it.
    pub(super) async fn first_source(&self) -> Result<(String, String)> {
        let source = write(&self.store.context.db, google_setup::ensure_source).await?;
        let id = string_of(source.get("id")).unwrap_or_default();
        let scopes = google_auth::scopes(source.get("config"));
        let url = self.google.start(&id, &scopes, false)?;
        Ok((id, url))
    }

    async fn import_client(&self, path: &str) -> Result<JsValue> {
        let client = google_setup::read_client_file(path)?;
        self.store
            .context
            .vault
            .save("google-client", &client.credential())?;
        let (connector, url) = self.first_source().await?;
        Ok(value([
            ("configured", js(true)),
            ("client_type", js(client.kind)),
            ("client_id", js(client.client_id.as_str())),
            ("project_id", client.project_id.map_or(JsValue::Null, js)),
            ("connector_id", js(connector)),
            ("authorization_url", js(url)),
            ("expires_in_seconds", js(600)),
        ]))
    }

    /// The configuration of an existing Google source.
    pub(super) async fn google_source(&self, connector: &str) -> Result<Data> {
        let id = connector.to_owned();
        let query = "SELECT id,config FROM connectors WHERE id=$1 AND provider='google'";
        let row = self.store.read(move |sql| {
            one(sql, query, &[id.into()])?
                .map(|row| row_json(&row))
                .transpose()
        });
        let row = row.await?;
        check(row.is_some(), "Conector de Google inexistente", 404)?;
        Ok(Data::new(row.as_ref().and_then(|row| row.get("config"))))
    }

    /// The authorization URL of a source. `send` adds the Gmail send scope.
    pub(super) fn authorization(
        &self,
        connector: &str,
        mut config: Data,
        send: bool,
    ) -> Result<String> {
        if send {
            // Replies are read from the same mailbox, and a desktop client asks for every scope
            // in one consent.
            let message = "El envío por Gmail requiere mantener activada la lectura de Gmail";
            check(gmail_on(Some(config.value())), message, 409)?;
            config.set("gmail_send_enabled", true);
        }
        let scopes = google_auth::scopes(Some(config.value()));
        self.google.start(connector, &scopes, send)
    }

    async fn connect(&self, connector: String) -> Result<JsValue> {
        let config = self.google_source(&connector).await?;
        let url = self.authorization(&connector, config, false)?;
        Ok(value([
            ("authorization_url", js(url)),
            ("expires_in_seconds", js(600)),
        ]))
    }

    pub(super) async fn run(&self, call: Call) -> Result<JsValue> {
        let input = call.input;
        let id = input["id"].as_str().unwrap_or_default().to_owned();
        match call.operation.as_str() {
            "list_connectors" => self.list().await,
            "save_connector" => {
                let sent = call.raw;
                let work = move |sql: &Transaction<'_>| save(sql, &input, sent.as_ref());
                write(&self.store.context.db, work).await
            }
            "sync_sources" => self.sync_all().await,
            "sync_connector" => self.sync_one(input, false).await,
            "repair_google" => self.sync_one(input, true).await,
            "google_setup_status" => self.status().await,
            "import_google_client" => {
                let path = input["path"].as_str().unwrap_or_default();
                self.import_client(path).await
            }
            "connect_google" => self.connect(id).await,
            _ => Err(ContractError::new(404, "Operación de conexión inexistente").into()),
        }
    }
}
