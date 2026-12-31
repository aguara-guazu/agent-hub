//! `hub.db`: people, machines, clients, catalog, rules, audit and the preferences of the app.
//!
//! One connection. Every piece of work holds it from its first statement to its commit, so what it
//! checked is still true when it writes.

mod catalog;
mod machines;
mod people;
mod rules;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::time::Duration;

use hub_contracts::core::{new_id, now_iso};
use hub_contracts::modules::ModuleId;
use hub_js::JsValue;
use hub_memory::Switches;
use hub_memory::error::{Error, Result};
use hub_store::gate::{GateOptions, GatedDatabase};
use hub_store::locks::{
    Admission, DataHandleProvider, Registration, admission_for_lock, register_data_handle_provider,
};
use hub_store::paths::database_lock_path;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Params, Row, Transaction, TransactionBehavior, params_from_iter};

use crate::events::{Bus, Scope};
use crate::migrations::migrate;

pub use catalog::{External, NewServer, NewSkill, Server, Skill, Tool, column};
pub use machines::{Agent, Machine, NewAgent, Token};
pub use people::{ClientAccount, Membership, NewUser, Organization, Squad, User};
pub use rules::{AuditEvent, NewRule, NewToolCall, Rule, ToolCall};

pub const COLLABORATION: &str = "collaboration_enabled";
pub const PRIORITY: &str = "agent_hub_priority";
pub const AUTOMATIONS: &str = "automations_enabled";
pub const WORKDAY_HOURS: &str = "automations_workday_hours";
const DEFAULT_WORKDAY_HOURS: f64 = 8.0;
/// Id of the memory server the hub adds to the catalog.
pub const MEMORY_SERVER: &str = "memory_catalog_server_id";

/// Columns of a partial update.
pub type Fields = Vec<(&'static str, Value)>;

struct State {
    database: GatedDatabase,
    suspended: bool,
    restart_required: bool,
    closed: bool,
}

struct Inner {
    lock_path: PathBuf,
    state: Mutex<State>,
    settings: RwLock<HashMap<String, String>>,
    bus: Bus,
    purged: OnceLock<Box<Purged>>,
    registration: Mutex<Option<Registration>>,
}

type Purged = dyn Fn(&str) + Send + Sync;

#[derive(Clone)]
pub struct Store(Arc<Inner>);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn configure(connection: &Connection) -> Result<()> {
    let configured = connection.execute_batch("PRAGMA journal_mode = WAL");
    Ok(configured.map_err(hub_store::Error::from)?)
}

fn stored_settings(connection: &Connection) -> rusqlite::Result<HashMap<String, String>> {
    let mut statement = connection.prepare("SELECT key, value FROM app_settings")?;
    let settings = statement.query_map([], |row| Ok((text(row, "key")?, text(row, "value")?)))?;
    settings.collect()
}

impl Inner {
    fn open(&self, state: &mut State) -> Result<()> {
        let connection = state.database.reopen()?;
        configure(connection)?;
        let settings = stored_settings(connection).map_err(hub_store::Error::from)?;
        *self
            .settings
            .write()
            .unwrap_or_else(PoisonError::into_inner) = settings;
        state.suspended = false;
        Ok(())
    }

    fn state(&self) -> Result<MutexGuard<'_, State>> {
        let state = locked(&self.state);
        if state.restart_required {
            return Err(hub_store::Error::unavailable("restart_required").into());
        }
        let admission = admission_for_lock(&self.lock_path)?;
        if admission != Admission::Open {
            return Err(admission.error().into());
        }
        if state.suspended || state.closed {
            return Err(hub_store::Error::unavailable("database_suspended").into());
        }
        Ok(state)
    }
}

struct Provider(Weak<Inner>);

impl DataHandleProvider for Provider {
    fn suspend(&self) -> hub_store::Result<bool> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(false);
        };
        let mut state = locked(&inner.state);
        if state.suspended || state.closed {
            return Ok(false);
        }
        state.suspended = true;
        state.database.release()?;
        Ok(true)
    }

    fn resume(&self) -> hub_store::Result<()> {
        let Some(inner) = self.0.upgrade() else {
            return Ok(());
        };
        let mut state = locked(&inner.state);
        if !state.suspended || state.closed {
            return Ok(());
        }
        inner.open(&mut state).map_err(|error| {
            state.restart_required = true;
            match error {
                Error::Store(error) => error,
                Error::Refused(error) => hub_store::Error::rejected(error.message),
            }
        })
    }

    fn restart_required(&self) {
        if let Some(inner) = self.0.upgrade() {
            let mut state = locked(&inner.state);
            state.restart_required = true;
            state.suspended = true;
        }
    }
}

impl Store {
    pub fn open(file: &Path) -> Result<Self> {
        let options = GateOptions {
            busy_timeout: Duration::from_secs(5),
            ..GateOptions::default()
        };
        let database = GatedDatabase::open(file, options)?;
        configure(database.connection()?)?;
        migrate(database.connection()?, &database.identity().path)?;
        let settings = stored_settings(database.connection()?).map_err(hub_store::Error::from)?;
        let lock_path = database_lock_path(&database.identity().path)?;
        let inner = Arc::new(Inner {
            lock_path: lock_path.clone(),
            state: Mutex::new(State {
                database,
                suspended: false,
                restart_required: false,
                closed: false,
            }),
            settings: RwLock::new(settings),
            bus: Bus::default(),
            purged: OnceLock::new(),
            registration: Mutex::default(),
        });
        let provider = Arc::new(Provider(Arc::downgrade(&inner)));
        let registration = register_data_handle_provider(&lock_path, provider)?;
        *locked(&inner.registration) = Some(registration);
        Ok(Self(inner))
    }

    pub fn bus(&self) -> &Bus {
        &self.0.bus
    }

    /// `remove` deletes what a server has outside the database, once its row is gone for good.
    pub fn on_server_purged(&self, remove: impl Fn(&str) + Send + Sync + 'static) {
        // Set once, when the server starts.
        let _ = self.0.purged.set(Box::new(remove));
    }

    pub fn setting(&self, key: &str) -> Option<String> {
        let settings = self.0.settings.read();
        let settings = settings.unwrap_or_else(PoisonError::into_inner);
        settings.get(key).cloned()
    }

    /// Of the person, as the settings show it.
    pub fn workday_hours(&self) -> f64 {
        let hours = self.setting(WORKDAY_HOURS);
        let hours = hours.and_then(|hours| hours.parse::<f64>().ok());
        let hours = hours.filter(|hours| (1.0..=24.0).contains(hours));
        hours.unwrap_or(DEFAULT_WORKDAY_HOURS)
    }

    /// A preference that is on until the person turns it off.
    pub fn on(&self, key: &str) -> bool {
        self.setting(key).as_deref() != Some("0")
    }

    /// Runs `work` in one transaction, that waits at its start for another program that writes, and
    /// then tells whoever waits for the policy it changed.
    pub fn work<T>(&self, work: impl FnOnce(&Sql<'_>) -> Result<T>) -> Result<T> {
        let state = self.0.state()?;
        // One that reads before it writes fails at once if another program wrote in between.
        let turn = TransactionBehavior::Immediate;
        let transaction = Transaction::new_unchecked(state.database.connection()?, turn)
            .map_err(hub_store::Error::from)?;
        let sql = Sql {
            connection: &transaction,
            store: self,
            settings: RefCell::default(),
            changes: RefCell::default(),
            purged: RefCell::default(),
        };
        let done = work(&sql)?;
        let (settings, changes) = (sql.settings.take(), sql.changes.take());
        let purged = sql.purged.take();
        transaction.commit().map_err(hub_store::Error::from)?;
        if !settings.is_empty() {
            let mut stored = self.0.settings.write();
            let stored = stored.as_deref_mut();
            stored
                .unwrap_or_else(|poisoned| poisoned.get_mut())
                .extend(settings);
        }
        drop(state);
        for keys in changes {
            self.0.bus.publish(&keys);
        }
        if let Some(remove) = self.0.purged.get() {
            purged.iter().for_each(|server| remove(server));
        }
        Ok(done)
    }

    pub fn close(&self) -> Result<()> {
        let mut state = locked(&self.0.state);
        if !state.closed && !state.suspended {
            state.database.release()?;
        }
        state.closed = true;
        *locked(&self.0.registration) = None;
        Ok(())
    }
}

impl Switches for Store {
    fn enabled(&self, module: ModuleId) -> bool {
        self.on(module.definition().setting)
    }

    /// The gate of the collaboration of the memory: without the agents there is none. What the
    /// settings and the catalog read is the switch alone.
    fn collaboration(&self) -> bool {
        self.enabled(ModuleId::Agents) && self.on(COLLABORATION)
    }
}

/// The database inside one piece of work.
pub struct Sql<'a> {
    connection: &'a Connection,
    store: &'a Store,
    settings: RefCell<HashMap<String, String>>,
    changes: RefCell<Vec<Vec<String>>>,
    purged: RefCell<Vec<String>>,
}

type Read<T> = fn(&Row<'_>) -> rusqlite::Result<T>;

impl Sql<'_> {
    fn all<T>(&self, query: &str, params: impl Params, read: Read<T>) -> Result<Vec<T>> {
        let found = || -> rusqlite::Result<Vec<T>> {
            let mut statement = self.connection.prepare_cached(query)?;
            statement.query_map(params, read)?.collect()
        };
        Ok(found().map_err(hub_store::Error::from)?)
    }

    fn one<T>(&self, query: &str, params: impl Params, read: Read<T>) -> Result<Option<T>> {
        Ok(self.all(query, params, read)?.into_iter().next())
    }

    pub fn run(&self, query: &str, params: impl Params) -> Result<usize> {
        let changed = self
            .connection
            .prepare_cached(query)
            .and_then(|mut statement| statement.execute(params));
        Ok(changed.map_err(hub_store::Error::from)?)
    }

    /// Adds a row with an id and dates of its own.
    fn insert(&self, table: &str, fields: Fields) -> Result<String> {
        let (id, at) = (new_id(), now_iso());
        let mut row: Fields = vec![("id", id.clone().into())];
        row.extend(fields);
        row.extend([("created_at", at.clone().into()), ("updated_at", at.into())]);
        self.insert_row(table, row)?;
        Ok(id)
    }

    fn insert_row(&self, table: &str, row: Fields) -> Result<()> {
        let names: Vec<&str> = row.iter().map(|(name, _)| *name).collect();
        let marks = vec!["?"; row.len()].join(", ");
        let query = format!(
            "INSERT INTO {table} ({}) VALUES ({marks})",
            names.join(", ")
        );
        self.run(
            &query,
            params_from_iter(row.into_iter().map(|(_, value)| value)),
        )?;
        Ok(())
    }

    fn update(&self, table: &str, id: &str, mut fields: Fields) -> Result<()> {
        if fields.is_empty() {
            return Ok(());
        }
        fields.push(("updated_at", now_iso().into()));
        let sets: Vec<String> = fields
            .iter()
            .map(|(name, _)| format!("{name} = ?"))
            .collect();
        let query = format!("UPDATE {table} SET {} WHERE id = ?", sets.join(", "));
        let values = fields.into_iter().map(|(_, value)| value);
        self.run(
            &query,
            params_from_iter(values.chain([id.to_owned().into()])),
        )?;
        Ok(())
    }

    pub fn setting(&self, key: &str) -> Option<String> {
        let changed = self.settings.borrow().get(key).cloned();
        changed.or_else(|| self.store.setting(key))
    }

    pub fn on(&self, key: &str) -> bool {
        self.setting(key).as_deref() != Some("0")
    }

    pub fn module(&self, module: ModuleId) -> bool {
        self.on(module.definition().setting)
    }

    pub fn set_switch(&self, key: &str, on: bool) -> Result<()> {
        self.set_setting(key, if on { "1" } else { "0" })
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.run(
            "INSERT INTO app_settings (key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) \
             DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            [key, value, &now_iso()],
        )?;
        let mut settings = self.settings.borrow_mut();
        settings.insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    /// Once the work is committed, the clients of `scope` that wait for a change look again.
    pub fn policy_changed(&self, scope: Scope, id: &str) -> Result<()> {
        let mut keys = match scope {
            Scope::Agent => Vec::new(),
            Scope::User => self.agent_ids_of_user(id)?,
        };
        for agent in &mut keys {
            *agent = Scope::Agent.key(agent);
        }
        keys.push(scope.key(id));
        self.changes.borrow_mut().push(keys);
        Ok(())
    }
}

/// `?, ?, ?`
fn marks(count: usize) -> String {
    vec!["?"; count].join(",")
}

fn maybe(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(name)? {
        ValueRef::Null => None,
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(hub_js::format_number(number)),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    })
}

fn text(row: &Row<'_>, name: &str) -> rusqlite::Result<String> {
    Ok(maybe(row, name)?.unwrap_or_default())
}

fn flag(row: &Row<'_>, name: &str) -> rusqlite::Result<bool> {
    Ok(text(row, name)? == "1")
}

/// `None` when the column is empty or cannot be read.
fn json(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<JsValue>> {
    Ok(hub_js::parse(&text(row, name)?).ok())
}

fn list(row: &Row<'_>, name: &str) -> rusqlite::Result<JsValue> {
    Ok(json(row, name)?.unwrap_or_else(|| JsValue::Array(Vec::new())))
}

fn map(row: &Row<'_>, name: &str) -> rusqlite::Result<JsValue> {
    Ok(json(row, name)?.unwrap_or_else(|| JsValue::Object(Vec::new())))
}

fn stored(value: &JsValue) -> Value {
    hub_js::stringify(value).into()
}
