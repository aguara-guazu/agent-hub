//! Scheduling and running of the imports.

use hub_contracts::ContractError;
use hub_js::{JsValue, parse_date};
use hub_store::{Param, Row, Transaction};

use crate::connectors::Connections;
use crate::connectors::google_auth::{GMAIL_SCOPE, GoogleAuth};
use crate::connectors::http::ProviderHttp;
use crate::connectors::values::given;
use crate::data::{Data, js, object, string, truthy};
use crate::error::Result;
use crate::jobs::enqueue;
use crate::module::{Job, JobFailure, JobRun};
use crate::sql::{flag, json, one, text, write};
use crate::store::Store;

pub(super) const KINDS: &[&str] = &["sync", "gmail", "google_document", "google_repair"];

/// Mail is polled apart from the full Google sync, which reads calendar windows and Meet records
/// again on every run.
const GMAIL_POLL_SECONDS: i64 = 120;
const GMAIL_RETRY_SECONDS: i64 = 1800;

pub(super) struct Connector {
    pub id: String,
    pub provider: String,
    pub config: JsValue,
    pub project_ids: JsValue,
    pub cursor: JsValue,
}

impl Connector {
    fn of(row: &Row) -> Result<Self> {
        let value = json(row)?;
        let column = |name: &str| value.get(name).cloned().unwrap_or(JsValue::Null);
        Ok(Self {
            id: text(row, "id"),
            provider: text(row, "provider"),
            config: column("config"),
            project_ids: column("project_ids"),
            cursor: column("cursor"),
        })
    }
}

/// What a provider needs to import one source.
pub(super) struct Import<'a> {
    pub store: &'a Store,
    pub connector: Connector,
    /// The secrets of the source, as the vault holds them.
    pub credentials: Data,
    pub http: ProviderHttp,
    pub google: &'a GoogleAuth,
    pub run: &'a dyn JobRun,
}

impl Import<'_> {
    /// A secret of the source, absent when it is empty.
    pub fn credential(&self, name: &str) -> Option<String> {
        let value = self.credentials.get(name);
        value.filter(|value| truthy(Some(value)))?;
        string(value)
    }

    /// Imports `input` as the provider of the source.
    pub async fn ingest(&self, input: JsValue) -> Result<()> {
        let actor = format!("connector:{}", self.connector.provider);
        let input = input.to_serde();
        self.store.ingest(Some(&input), &actor, false).await?;
        Ok(())
    }
}

/// The state and the last move of the newest job of `query`, in Unix milliseconds.
fn last_job(sql: &Transaction<'_>, query: &str, id: &str) -> Result<Option<(String, i64)>> {
    let row = one(sql, query, &[id.into()])?;
    Ok(row.map(|row| {
        let at = parse_date(&text(&row, "updated_at")).unwrap_or_default();
        (text(&row, "state"), at)
    }))
}

fn active(job: &Option<(String, i64)>) -> bool {
    let state = job.as_ref().map(|(state, _)| state.as_str());
    matches!(state, Some("queued" | "running" | "waiting"))
}

impl Connections {
    fn granted_mailbox(&self, id: &str, config: Option<&JsValue>) -> Result<bool> {
        let off = match config.and_then(|config| config.get("gmail_enabled")) {
            Some(JsValue::Bool(flag)) => !flag,
            Some(JsValue::Number(number)) => *number == 0.0,
            value => string(value).as_deref() == Some("false"),
        };
        Ok(!off && self.google.granted(id, GMAIL_SCOPE)?)
    }

    /// Queues the imports that are due and returns when the next one is.
    pub(super) async fn schedule_imports(&self) -> Result<Option<i64>> {
        let this = self.clone();
        let queued = write(&self.store.context.db, move |sql| this.queue_due(sql)).await?;
        if queued {
            self.store.changed();
        }
        let this = self.clone();
        self.store.read(move |sql| this.next_import_at(sql)).await
    }

    fn queue_due(&self, sql: &Transaction<'_>) -> Result<bool> {
        let due = sql.query(
            "SELECT c.* FROM connectors c WHERE c.enabled=1 AND (c.last_success_at IS NULL OR \
             c.last_success_at<strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||c.interval_minutes||\
             ' minutes')) AND NOT EXISTS(SELECT 1 FROM jobs j WHERE j.kind='sync' AND \
             j.payload->>'connector_id'=c.id AND j.payload->>'since' IS NULL AND (j.state IN \
             ('queued','running','waiting') OR j.updated_at>strftime('%Y-%m-%dT%H:%M:%fZ','now',\
             '-'||c.interval_minutes||' minutes')))",
            &[],
        )?;
        let mut queued = !due.is_empty();
        for row in &due {
            let id = text(row, "id");
            let payload = object([("connector_id", js(id.as_str()))]);
            enqueue(sql, "sync", payload, &format!("sync:{id}"))?;
        }
        let ago = |seconds: i64| Param::Text(format!("-{seconds} seconds"));
        let mailboxes = sql.query(
            "SELECT c.* FROM connectors c WHERE c.enabled=1 AND c.provider='google' AND \
             COALESCE(c.config->>'gmail_enabled',1) NOT IN (0,'false') AND NOT EXISTS(SELECT 1 \
             FROM jobs j WHERE j.kind='gmail' AND j.payload->>'connector_id'=c.id AND (j.state IN \
             ('queued','running','waiting') OR j.updated_at>strftime('%Y-%m-%dT%H:%M:%fZ','now',\
             CASE WHEN j.state='completed' THEN $1 ELSE $2 END)))",
            &[ago(GMAIL_POLL_SECONDS), ago(GMAIL_RETRY_SECONDS)],
        )?;
        for row in &mailboxes {
            let id = text(row, "id");
            if self.google.granted(&id, GMAIL_SCOPE)? {
                let payload = object([("connector_id", js(id.as_str()))]);
                enqueue(sql, "gmail", payload, &format!("gmail:{id}"))?;
                queued = true;
            }
        }
        Ok(queued)
    }

    /// Jobs that are on their way wake the loop when they end.
    fn next_import_at(&self, sql: &Transaction<'_>) -> Result<Option<i64>> {
        let mut next: Option<i64> = None;
        let mut consider = |at: i64| next = Some(next.map_or(at, |next| next.min(at)));
        for row in sql.query("SELECT * FROM connectors WHERE enabled=1", &[])? {
            let id = text(&row, "id");
            let sync = last_job(
                sql,
                "SELECT state,updated_at FROM jobs WHERE kind='sync' AND \
                 payload->>'connector_id'=$1 AND payload->>'since' IS NULL ORDER BY updated_at \
                 DESC LIMIT 1",
                &id,
            )?;
            if !active(&sync) {
                let minutes = row.number("interval_minutes").unwrap_or_default();
                let interval = (minutes * 60_000.0) as i64;
                let success = row.text("last_success_at").and_then(parse_date);
                let success = success.map_or(0, |at| at.saturating_add(interval));
                let job = sync.map_or(0, |(_, at)| at.saturating_add(interval));
                consider(success.max(job));
            }
            if text(&row, "provider") != "google" {
                continue;
            }
            let value = json(&row)?;
            if !self.granted_mailbox(&id, value.get("config"))? {
                continue;
            }
            let mail = last_job(
                sql,
                "SELECT state,updated_at FROM jobs WHERE kind='gmail' AND \
                 payload->>'connector_id'=$1 ORDER BY updated_at DESC LIMIT 1",
                &id,
            )?;
            if active(&mail) {
                continue;
            }
            consider(mail.map_or(0, |(state, at)| {
                let done = state == "completed";
                let seconds = if done {
                    GMAIL_POLL_SECONDS
                } else {
                    GMAIL_RETRY_SECONDS
                };
                at.saturating_add(seconds * 1000)
            }));
        }
        Ok(next)
    }

    /// Runs a job of a source; how a `sync` failed is noted on the source.
    pub(super) async fn run_import(
        &self,
        job: &Job,
        run: &dyn JobRun,
    ) -> std::result::Result<(), JobFailure> {
        let id = string(job.payload.get("connector_id")).unwrap_or_default();
        let historical = truthy(job.payload.get("since"));
        let done = self.import(job, &id, run).await;
        if let Err(failure) = &done
            && job.kind == "sync"
            && let Some(error) = &failure.error
        {
            let message = &error.message;
            let message = match historical {
                true => format!("Período histórico: {message}"),
                false => message.clone(),
            };
            let query = "UPDATE connectors SET last_error=$2 WHERE id=$1";
            let noted = write(&self.store.context.db, move |sql| {
                sql.query(query, &[id.into(), message.into()])?;
                Ok(())
            });
            // The failure of the import is the one to report.
            let _ = noted.await;
        }
        done
    }

    async fn import(
        &self,
        job: &Job,
        id: &str,
        run: &dyn JobRun,
    ) -> std::result::Result<(), JobFailure> {
        let wanted = id.to_owned();
        let found = self.store.read(move |sql| {
            let query = "SELECT * FROM connectors WHERE id=$1";
            let row = one(sql, query, &[wanted.into()])?;
            row.map(|row| Ok((Connector::of(&row)?, flag(&row, "enabled"))))
                .transpose()
        });
        let Some((connector, enabled)) = found.await? else {
            return Err(ContractError::new(404, "El conector ya no existe").into());
        };
        if !enabled {
            return Err(ContractError::new(409, "El conector está pausado").into());
        }
        let credentials = self.store.context.vault.read(&connector.id);
        let credentials = credentials.map_err(crate::error::Error::Store)?;
        let credentials = Data::new(credentials.as_ref().map(|secret| secret.expose()));
        let import = Import {
            store: &self.store,
            connector,
            credentials,
            http: ProviderHttp::new(self.web.clone(), run.cancel().clone()),
            google: &self.google,
            run,
        };
        let asked = |name: &str| string(job.payload.get(name));
        match job.kind.as_str() {
            "gmail" => {
                import.gmail().await?;
                let synced = import.connector.id.clone();
                let query = "UPDATE connectors SET last_error=NULL WHERE id=$1 AND last_error LIKE 'Gmail:%'";
                write(&self.store.context.db, move |sql| {
                    sql.query(query, &[synced.into()])?;
                    Ok(())
                })
                .await?;
                return Ok(());
            }
            "google_repair" => return import.google_repair().await,
            "google_document" => {
                let related = given(job.payload.get("meeting_entity_id"))
                    .or_else(|| job.payload.get("event_entity_id"));
                let document = asked("document_id").unwrap_or_default();
                let related = string(related);
                return import
                    .google_document(&document, related.as_deref(), None)
                    .await;
            }
            _ => {}
        }
        if truthy(job.payload.get("since")) {
            let since = asked("since").unwrap_or_default();
            let until = asked("until").unwrap_or_default();
            return import.google_range(&since, &until).await;
        }
        match import.connector.provider.as_str() {
            "google" => import.google().await?,
            "notion" => import.notion().await?,
            "slack" => import.slack().await?,
            "jira" => import.jira().await?,
            _ => return Err(ContractError::internal().into()),
        }
        let synced = import.connector.id.clone();
        let query = "UPDATE connectors SET last_success_at=now(),last_error=NULL WHERE id=$1";
        write(&self.store.context.db, move |sql| {
            sql.query(query, &[synced.into()])?;
            Ok(())
        })
        .await?;
        Ok(())
    }
}
