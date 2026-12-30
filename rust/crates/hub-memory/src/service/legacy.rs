//! Brings in the copies that the versions before 0.17 made: one JSON text with every table and
//! every original.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::JsValue;
use hub_store::{Param, Transaction, publish, vector};
use sha2::{Digest, Sha256};

use crate::data::{Data, hash, js, object as value, to_text, truthy};
use crate::error::{Error, Result};
use crate::projects::sources::{is_original, originals, private_folder};
use crate::sql::{count, exists, one, param, read_blocking, text, write_blocking};
use crate::store::Store;

/// The version of the tables that 1.0.3 writes. The first one had only the `REQUIRED` ones.
const VERSION: f64 = 31.0;

const REQUIRED: &[&str] = &[
    "entities",
    "connectors",
    "sources",
    "versions",
    "identities",
    "fragments",
    "fragment_projects",
    "links",
    "evidence",
    "link_evidence",
    "embeddings",
    "collection_records",
    "record_evidence",
    "rules",
    "rule_runs",
    "changes",
];

const LATER: &[&str] = &[
    "tasks",
    "task_evidence",
    "task_events",
    "agent_sessions",
    "agent_notes",
    "chat_channels",
    "chat_sessions",
    "chat_threads",
    "chat_messages",
    "chat_deliveries",
    "chat_read_receipts",
    "chat_team_plans",
    "chat_team_members",
    "chat_team_events",
    "chat_work_state",
    "chat_work_events",
    "chat_watchdog_observations",
    "chat_watchdog_events",
    "chat_turn_state",
    "chat_turn_alerts",
    "chat_turns",
    "chat_status_notices",
    "usage_quota_bindings",
    "usage_quota_pools",
    "usage_quota_memberships",
    "usage_quota_transitions",
    "usage_quota_notices",
    "schedules",
    "schedule_constraints",
    "schedule_runs",
    "schedule_run_attempts",
    "schedule_run_phases",
    "schedule_deliveries",
    "schedule_artifacts",
    "schedule_item_states",
    "schedule_events",
    "process_incidents",
    "decision_exclusions",
    "liveness_incidents",
    "progress_checkpoints",
    "project_automation",
    "project_delegations",
    "project_repositories",
    "push_candidates",
    "project_status_snapshots",
    "hour_estimates",
    "interhub_thread_staging",
    "hub_stops",
    "hub_stop_targets",
    "hub_stop_member_receipts",
    "hub_stop_events",
    "usage_session_links",
    "usage_consumption_hourly",
    "usage_consumption_hourly_origin",
    "assistant_profiles",
    "assistant_cases",
    "assistant_work",
    "assistant_messages",
    "assistant_usage",
    "assistant_portfolio_policy",
    "assistant_overview_messages",
    "project_archive_state",
    "assistant_notice_days",
    "assistant_notice_batches",
];

/// Of a value and of a text: more than any copy has, and less than the memory of a computer.
const MAX_VALUE: usize = 64 * 1024 * 1024;
const MAX_TEXT: usize = 16 * 1024 * 1024;

fn broken() -> Error {
    let message = "El archivo no es un respaldo JSON de Agent Hub o está dañado";
    ContractError::new(422, message).into()
}

/// Takes from a JSON text one value at a time.
struct Reader<R> {
    input: BufReader<R>,
}

impl<R: Read> Reader<R> {
    fn new(input: R) -> Result<Self> {
        let mut input = BufReader::with_capacity(1 << 20, input);
        if input.fill_buf()?.starts_with("\u{feff}".as_bytes()) {
            input.consume(3);
        }
        Ok(Self { input })
    }

    /// The next one that is not a space, without taking it.
    fn peek(&mut self) -> Result<Option<u8>> {
        loop {
            let next = self.input.fill_buf()?.first().copied();
            match next {
                Some(b' ' | b'\t' | b'\n' | b'\r') => self.input.consume(1),
                next => return Ok(next),
            }
        }
    }

    fn take(&mut self, expected: u8) -> Result<bool> {
        let found = self.peek()? == Some(expected);
        if found {
            self.input.consume(1);
        }
        Ok(found)
    }

    fn expect(&mut self, expected: u8) -> Result<()> {
        match self.take(expected)? {
            true => Ok(()),
            false => Err(broken()),
        }
    }

    /// Whether another item follows the one that was read.
    fn follows(&mut self, closing: u8) -> Result<bool> {
        if self.take(closing)? {
            return Ok(false);
        }
        self.expect(b',')?;
        Ok(true)
    }

    fn value(&mut self) -> Result<JsValue> {
        self.peek()?;
        let mut raw = Vec::new();
        let (mut depth, mut start) = (0_usize, None);
        let mut escaped = false;
        while let Some(byte) = self.input.fill_buf()?.first().copied() {
            let ends = matches!(byte, b',' | b':' | b']' | b'}');
            if ends && start.is_none() && depth == 0 {
                break;
            }
            self.input.consume(1);
            raw.push(byte);
            if raw.len() > MAX_VALUE || start.is_some_and(|start| raw.len() - start > MAX_TEXT) {
                return Err(broken());
            }
            match byte {
                _ if escaped => escaped = false,
                b'\\' if start.is_some() => escaped = true,
                b'"' if start.is_some() => start = None,
                _ if start.is_some() => {}
                b'"' => start = Some(raw.len()),
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth -= 1,
                _ => {}
            }
        }
        let raw = String::from_utf8_lossy(&raw);
        hub_js::parse(&raw).map_err(|_| broken())
    }

    /// The name of a member of an object, up to its value.
    fn key(&mut self) -> Result<String> {
        let JsValue::String(key) = self.value()? else {
            return Err(broken());
        };
        self.expect(b':')?;
        Ok(key.to_string_lossy())
    }

    /// Calls `each` where the value of every member begins.
    fn members(&mut self, mut each: impl FnMut(&mut Self, String) -> Result<()>) -> Result<()> {
        self.expect(b'{')?;
        if self.take(b'}')? {
            return Ok(());
        }
        loop {
            let key = self.key()?;
            each(self, key)?;
            if !self.follows(b'}')? {
                return Ok(());
            }
        }
    }

    fn items(&mut self, mut each: impl FnMut(JsValue) -> Result<()>) -> Result<()> {
        self.expect(b'[')?;
        if self.take(b']')? {
            return Ok(());
        }
        loop {
            each(self.value()?)?;
            if !self.follows(b']')? {
                return Ok(());
            }
        }
    }
}

/// `Number(value)` of what a column of numbers may hold.
fn number(value: Option<&JsValue>) -> f64 {
    match value {
        Some(JsValue::Number(number)) => *number,
        Some(JsValue::Bool(flag)) => f64::from(u8::from(*flag)),
        Some(JsValue::String(text)) => text.to_string_lossy().trim().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// A value as a column of this declared type keeps it.
fn stored(kind: &str, value: &JsValue) -> Result<Param> {
    if *value == JsValue::Null {
        return Ok(Param::Null);
    }
    Ok(match kind {
        "JSON" => Param::Json(value.clone()),
        "BOOLEAN" => Param::Bool(truthy(Some(value))),
        "INTEGER" => Param::Number(number(Some(value))),
        // A vector travels as text.
        "BLOB" => {
            let list = match value {
                JsValue::String(text) => hub_js::parse(&text.to_string_lossy())?,
                value => value.clone(),
            };
            let JsValue::Array(items) = list else {
                return Err(broken());
            };
            let items: Vec<f64> = items.iter().map(|item| number(Some(item))).collect();
            Param::Blob(vector::stored(&items))
        }
        _ => param(Some(value)),
    })
}

/// A row as it comes back: a copy has no authority over the processes, the permissions or the
/// sessions of the computer where it was made.
fn restored(table: &str, row: JsValue, version: f64, exported_at: &str) -> Data {
    let mut row = Data::new(Some(&row));
    let state = row.get("state").map(to_text).unwrap_or_default();
    let is = |states: &[&str]| states.contains(&state.as_str());
    let next = |key: &str| JsValue::Number(number(row.get(key)) + 1.0);
    let changes = match table {
        "chat_channels" => {
            let mut changes = Vec::new();
            if version < 7.0 {
                let path = row.get("path").map_or("undefined".to_owned(), to_text);
                changes.push(("scope_key", js(format!("git:{path}"))));
                changes.push(("orca_workspace_id", JsValue::Null));
            }
            if row.string("kind").as_deref() == Some("virtual") && !row.truthy("closed_at") {
                changes.push(("closed_at", js(exported_at)));
                changes.push(("virtual_path", JsValue::Null));
            }
            changes
        }
        "assistant_notice_batches" => {
            vec![("consumer", JsValue::Null), ("lease_until", JsValue::Null)]
        }
        "assistant_profiles" => {
            let mut config = Data::new(row.get("config"));
            config.set("active", false);
            vec![
                ("config", config.into_value()),
                ("version", next("version")),
            ]
        }
        "assistant_cases" if is(&["open", "sending", "uncertain"]) => {
            let sent = row.truthy("send_id");
            let state = js(if sent { "uncertain" } else { "closed" });
            let revision = next("revision");
            vec![
                ("state", state),
                ("draft", JsValue::Null),
                ("revision", revision),
            ]
        }
        "assistant_work" if is(&["running", "queued", "blocked", "paused"]) => {
            vec![("state", js("cancelled")), ("lease_pid", JsValue::Null)]
        }
        "usage_quota_notices" => {
            vec![
                ("read_at", js(exported_at)),
                ("notified_at", js(exported_at)),
            ]
        }
        "usage_quota_pools" => vec![("active", js(false))],
        "usage_quota_bindings" => {
            let version = next("binding_version");
            vec![("active", js(false)), ("binding_version", version)]
        }
        "chat_team_plans" if !is(&["completed", "cancelled"]) => vec![("state", js("paused"))],
        "chat_team_members" => {
            let mut changes = vec![
                ("runtime", JsValue::Null),
                ("invitation_hash", JsValue::Null),
                ("invitation_expires_at", JsValue::Null),
            ];
            if is(&[
                "prepared",
                "workspace_intent",
                "workspace_created",
                "launch_intent",
                "accepted",
                "unknown",
            ]) {
                changes.push(("state", js("paused")));
            }
            changes
        }
        "hub_stops" if !is(&["resumed", "postponed", "cancelled"]) => {
            let reason = "restored_without_process_authority";
            let detail = "El respaldo no conserva autoridad sobre procesos locales.";
            vec![
                ("state", js("cancelled")),
                ("terminal_reason", js(reason)),
                ("gate_owner", JsValue::Null),
                ("last_error_code", js(reason)),
                ("last_error_detail", js(detail)),
                ("updated_at", js(exported_at)),
            ]
        }
        _ => Vec::new(),
    };
    for (key, value) in changes {
        row.put(key.into(), value);
    }
    row
}

/// The same for what needs all the rows: nothing that was waiting starts, is repeated or gives a
/// notice.
fn settle(sql: &Transaction<'_>, version: f64, exported_at: &str) -> Result<()> {
    // Before the receipts of each session, a read message was a read delivery.
    sql.query(
        "INSERT OR IGNORE INTO chat_read_receipts(session_id,message_id,read_at) \
         SELECT recipient_id,message_id,read_at FROM chat_deliveries WHERE read_at IS NOT NULL",
        &[],
    )?;
    let dated = [
        "UPDATE chat_turn_state SET alerted_at=COALESCE(alerted_at,$1)",
        "UPDATE chat_turns SET alerted_at=COALESCE(alerted_at,$1)",
        "UPDATE chat_deliveries SET cancelled_at=COALESCE(cancelled_at,$1),\
         error='Aviso histórico restaurado' WHERE handled_at IS NULL AND message_id IN \
         (SELECT message_id FROM chat_turn_alerts)",
        "UPDATE chat_status_notices SET cancelled_at=COALESCE(cancelled_at,$1),\
         error='Aviso histórico restaurado'",
        "UPDATE schedule_runs SET state='interrupted',error_code='hub_restart',\
         finished_at=COALESCE(finished_at,$1),next_attempt_at=NULL \
         WHERE state IN ('pending','running','deferred')",
        "UPDATE liveness_incidents SET status='resolved',resolved_at=COALESCE(resolved_at,$1),\
         resolution='restored' WHERE status='open'",
        "UPDATE progress_checkpoints SET status='closed',closed_at=$1,closed_reason='restored' \
         WHERE closed_at IS NULL",
    ];
    for query in dated {
        sql.query(query, &[exported_at.into()])?;
    }
    let undated = [
        "UPDATE chat_threads SET archived_notice=1 WHERE id IN (\
         SELECT m.thread_id FROM chat_turn_alerts a JOIN chat_messages m ON m.id=a.message_id \
         JOIN chat_sessions s ON s.id=m.author_id \
         WHERE s.agent_id='agenthub-system' AND s.cli_kind='hub') AND NOT EXISTS (\
         SELECT 1 FROM chat_messages m JOIN chat_sessions s ON s.id=m.author_id \
         WHERE m.thread_id=chat_threads.id AND (s.agent_id<>'agenthub-system' OR s.cli_kind<>'hub'))",
        "UPDATE chat_sessions SET label='Sin nick todavía' WHERE nickname IS NULL AND \
         cli_kind<>'hub'",
        "UPDATE schedules SET state='paused',paused_by='system',next_run_at=NULL \
         WHERE state='active'",
        "UPDATE schedule_run_attempts SET host_pid=NULL,host_started=NULL,cli_pid=NULL,\
         cli_started=NULL,boot_id=NULL,state=CASE WHEN state IN ('starting','running') \
         THEN 'orphan_unverified' ELSE state END",
        "UPDATE schedule_deliveries SET state=CASE WHEN state='sending' THEN 'uncertain' \
         ELSE 'skipped' END,error_code=COALESCE(error_code,'hub_restart') \
         WHERE state IN ('sending','pending')",
        "UPDATE schedule_artifacts SET effects='[]',authority='unavailable'",
        "UPDATE schedule_item_states SET state=CASE WHEN state='dispatching' THEN 'uncertain' \
         ELSE 'unverifiable' END WHERE state IN ('proposed','approved','dispatching')",
        "UPDATE project_automation SET enabled=0,coordinator_session_id=NULL",
    ];
    for query in undated {
        sql.query(query, &[])?;
    }
    if version < 29.0 {
        sql.query(
            "INSERT OR IGNORE INTO project_archive_state SELECT id,updated_at,NULL,1 \
             FROM entities WHERE kind='project' AND data->>'memory_state'='archived' AND \
             data->>'merged_into' IS NULL",
            &[],
        )?;
        sql.query(
            "UPDATE entities SET data=json_remove(data,'$.memory_state') WHERE id IN \
             (SELECT project_id FROM project_archive_state)",
            &[],
        )?;
    }
    Ok(())
}

/// The files this import added, to take them away if it does not end.
type Added = Arc<Mutex<Vec<PathBuf>>>;

/// An original is named by the hash of its content, so a file can be checked on its own and
/// putting it in place changes nothing for whoever already had it.
fn keep(directory: &Path, name: &str, content: &str, added: &Added) -> Result<()> {
    let digest = Sha256::digest(content.as_bytes());
    let plain: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let is = |digest: &str| name.strip_suffix(".json") == Some(digest);
    let intact = is(&plain) || is(&hash(&hub_js::parse(content).map_err(|_| broken())?));
    check(intact, "El respaldo tiene un original alterado", 422)?;
    let path = directory.join(name);
    match fs::symlink_metadata(&path) {
        Ok(entry) => {
            let regular = entry.is_file();
            check(
                regular,
                "El destino de un original no es un archivo regular",
                422,
            )?;
            if fs::read(&path)? == content.as_bytes() {
                return Ok(());
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let mut added = added.lock().unwrap_or_else(PoisonError::into_inner);
            added.push(path.clone());
        }
        Err(error) => return Err(error.into()),
    }
    Ok(publish(&path, content.as_bytes())?)
}

/// What is known of the copy while it is read.
struct Import<'a, 'b> {
    sql: &'a Transaction<'b>,
    directory: PathBuf,
    added: Added,
    header: Data,
    /// How many rows each table brought, in the order of the file.
    counts: Data,
    present: Vec<String>,
    /// The hash that the versions of each original say it has.
    named: HashMap<String, String>,
    kept: HashSet<String>,
}

impl Import<'_, '_> {
    fn table<R: Read>(&mut self, reader: &mut Reader<R>, table: &str) -> Result<()> {
        let known = REQUIRED.contains(&table) || LATER.contains(&table);
        let message = format!("Tabla desconocida en el respaldo: {table}");
        check(known, &message, 422)?;
        if !self.present.iter().any(|present| present == table) {
            self.present.push(table.to_owned());
        }
        let query = "SELECT name,upper(type) AS type FROM pragma_table_info($1) WHERE \
                     name<>'rid' AND name NOT IN ('values_z','values_version')";
        let columns = self.sql.query(query, &[table.into()])?;
        let columns: HashMap<String, String> = columns
            .iter()
            .map(|column| (text(column, "name"), text(column, "type")))
            .collect();
        let version = self.header.get("schema_version").cloned();
        let version = number(Some(&version.unwrap_or(JsValue::Number(0.0))));
        let exported_at = self.header.get("exported_at").map(to_text);
        let exported_at = exported_at.unwrap_or_default();
        let mut rows = self.brought(table);
        reader.items(|row| {
            let whole = matches!(row, JsValue::Object(_));
            check(whole, "Fila inválida en el respaldo", 422)?;
            let mut row = restored(table, row, version, &exported_at);
            row.remove("search_text");
            if table == "connectors" && row.get("enabled").is_some() {
                // It has to be authorized again: a copy does not carry the credentials.
                row.set("enabled", false);
            }
            if table == "versions" {
                self.version(&row)?;
            }
            let JsValue::Object(fields) = row.into_value() else {
                return Err(broken());
            };
            let (mut names, mut values) = (Vec::new(), Vec::new());
            for (name, value) in &fields {
                let name = name.to_string_lossy();
                let kind = columns.get(&name);
                let kind = kind.ok_or_else(|| {
                    ContractError::new(422, "El respaldo contiene columnas desconocidas")
                })?;
                values.push(stored(kind, value)?);
                names.push(format!("\"{name}\""));
            }
            let places: Vec<String> = (1..=names.len()).map(|at| format!("${at}")).collect();
            let (names, places) = (names.join(","), places.join(","));
            let query = format!("INSERT INTO {table}({names}) VALUES({places})");
            self.sql.query(&query, &values)?;
            rows += 1.0;
            Ok(())
        })?;
        if rows > 0.0 {
            self.counts.set(table, rows);
        }
        Ok(())
    }

    /// The rows of a table that have been read.
    fn brought(&self, table: &str) -> f64 {
        match self.counts.get(table) {
            Some(JsValue::Number(rows)) => *rows,
            _ => 0.0,
        }
    }

    fn version(&mut self, row: &Data) -> Result<()> {
        let named = |key: &str| row.get(key).map(to_text).unwrap_or_default();
        let (name, digest) = (named("original_path"), named("content_hash"));
        check(is_original(&name), "Ruta de original inválida", 422)?;
        let previous = self.named.insert(name, digest.clone());
        let same = previous.is_none_or(|previous| previous == digest);
        let message = "El respaldo tiene un original con hashes contradictorios";
        Ok(check(same, message, 422)?)
    }

    fn original(&mut self, name: String, content: &JsValue) -> Result<()> {
        check(is_original(&name), "Ruta de original inválida", 422)?;
        let new = !self.kept.contains(&name);
        check(new, "El respaldo contiene un original duplicado", 422)?;
        let JsValue::String(content) = content else {
            let message = "Original inválido en el respaldo";
            return Err(ContractError::new(422, message).into());
        };
        let content = content.to_string_lossy();
        keep(&self.directory, &name, &content, &self.added)?;
        self.kept.insert(name);
        Ok(())
    }

    fn read<R: Read>(&mut self, reader: &mut Reader<R>) -> Result<()> {
        reader.members(|reader, key| {
            match key.as_str() {
                "tables" => reader.members(|reader, table| self.table(reader, &table))?,
                "originals" => reader.members(|reader, name| {
                    let content = reader.value()?;
                    self.original(name, &content)
                })?,
                "format" | "schema_version" | "exported_at" => {
                    let value = reader.value()?;
                    self.header.put(key.as_str().into(), value);
                }
                _ => return Err(broken()),
            }
            Ok(())
        })?;
        match reader.peek()? {
            None => Ok(()),
            Some(_) => Err(broken()),
        }
    }

    /// Everything the copy says it has is here, and nothing else.
    fn finish(mut self) -> Result<JsValue> {
        let format = self.header.string("format");
        let ours = format.as_deref() == Some("agenthub-memory-v1");
        check(ours, "Formato de respaldo inválido", 422)?;
        let version = number(self.header.get("schema_version"));
        let fits = version.fract() == 0.0 && (1.0..=VERSION).contains(&version);
        let message = "El respaldo requiere una versión de esquema compatible";
        check(fits, message, 422)?;
        let exported_at = self.header.get("exported_at").map(to_text);
        let exported_at = exported_at.unwrap_or_default();
        let dated = !exported_at.is_empty();
        check(dated, "El respaldo no tiene fecha de exportación", 422)?;
        for table in REQUIRED {
            let present = self.present.iter().any(|present| present == table);
            check(present, &format!("Falta la tabla {table}"), 422)?;
        }
        // A person may use other parts of the memory without having any entity.
        for table in &self.present {
            let query = format!("SELECT count(*) AS n FROM {table}");
            let (found, brought) = (
                count(one(self.sql, &query, &[])?.as_ref(), "n"),
                self.brought(table),
            );
            let message =
                format!("Los conteos importados no coinciden: {table} ({found} != {brought})");
            check((found - brought).abs() < 0.5, &message, 422)?;
        }
        settle(self.sql, version, &exported_at)?;
        let query = "SELECT count(*) AS n FROM chat_read_receipts";
        let receipts = count(one(self.sql, query, &[])?.as_ref(), "n");
        self.counts.set("chat_read_receipts", receipts);
        for (name, digest) in &self.named {
            let message = "El respaldo tiene un original faltante o inválido";
            check(self.kept.contains(name), message, 422)?;
            let own = name.strip_suffix(".json") == Some(digest);
            check(own, "El respaldo tiene un original alterado", 422)?;
        }
        let used = self.kept.iter().all(|name| self.named.contains_key(name));
        let message = "El respaldo tiene un original que no corresponde a ninguna versión";
        check(used, message, 422)?;
        #[allow(clippy::cast_precision_loss)]
        let originals = self.kept.len() as f64;
        Ok(value([
            ("imported", js(true)),
            ("schema_version", js(version)),
            ("exported_at", js(exported_at)),
            ("counts", self.counts.into_value()),
            ("originals", js(originals)),
        ]))
    }
}

/// Only over a memory without anything that the copy also has, so there is nothing to lose.
pub async fn import(store: &Store, path: PathBuf) -> Result<JsValue> {
    let started = Instant::now();
    let imported = store.with_originals(move |store| {
        let directory = originals(&store.context.directory);
        private_folder(&directory)?;
        let added = Added::default();
        let own = added.clone();
        let done = write_blocking(&store.context.db, move |sql| {
            let empty = !exists(sql, "SELECT id FROM entities LIMIT 1", &[])?;
            let message = "La importación requiere una memoria vacía para preservar los datos \
                           existentes";
            check(empty, message, 409)?;
            if path.is_dir() {
                return Err(broken());
            }
            let file = File::open(&path).map_err(|error| {
                let message = format!("No se pudo leer el respaldo: {error}");
                ContractError::new(422, message)
            })?;
            sql.query("PRAGMA defer_foreign_keys=ON", &[])?;
            let mut import = Import {
                sql,
                directory,
                added,
                header: Data::new(None),
                counts: Data::new(None),
                present: Vec::new(),
                named: HashMap::new(),
                kept: HashSet::new(),
            };
            import.read(&mut Reader::new(file)?)?;
            import.finish()
        });
        if done.is_err() {
            let query = "SELECT id FROM versions LIMIT 1";
            // A transaction whose end is not known keeps its files.
            if let Ok(false) = read_blocking(&store.context.db, |sql| exists(sql, query, &[])) {
                let added = own.lock().unwrap_or_else(PoisonError::into_inner);
                added.iter().for_each(|path| drop(fs::remove_file(path)));
            }
        }
        done
    });
    let mut imported = Data::new(Some(&imported.await?));
    #[allow(clippy::cast_precision_loss)]
    imported.set("duration_ms", started.elapsed().as_millis() as f64);
    Ok(imported.into_value())
}
