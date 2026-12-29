//! One SQLite connection configured as `packages/memory/src/database-engine.ts` configures it.

use crate::functions::{self, Vectors, locked, safe_integer};
use crate::value::{Cell, Param, Row};
use crate::{Error, Result};
use hub_js::JsValue;
use rusqlite::config::DbConfig;
use rusqlite::types::ValueRef;
use rusqlite::{CachedStatement, Connection, OpenFlags, Statement};
use std::cell::Cell as Counter;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const STATEMENT_CACHE: usize = 300;
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Writer,
    Reader,
    /// Writer connection before its PRAGMAs, used to read the schema version.
    Probe,
    /// Read-only connection with a small page cache.
    Maintenance,
}

#[derive(Clone, Copy)]
enum Conversion {
    Keep,
    Json,
    Bool,
}

struct Plan {
    names: Arc<[String]>,
    /// Destination of each result column; omitted columns have none.
    targets: Vec<Option<(usize, Conversion)>>,
}

impl Plan {
    fn new(statement: &Statement<'_>) -> Self {
        let mut names: Vec<String> = Vec::new();
        let targets = statement
            .columns()
            .zip(statement.columns_with_metadata())
            .map(|(column, origin)| {
                if origin.origin_name() == Some("rid") {
                    return None;
                }
                let label = column.name();
                let (name, conversion) = if let Some(name) = label.strip_suffix(":json") {
                    (name, Conversion::Json)
                } else if let Some(name) = label.strip_suffix(":bool") {
                    (name, Conversion::Bool)
                } else {
                    let declared = column.decl_type().map(str::to_ascii_uppercase);
                    let conversion = match declared.as_deref() {
                        Some("JSON") => Conversion::Json,
                        Some("BOOLEAN") => Conversion::Bool,
                        _ => Conversion::Keep,
                    };
                    (label, conversion)
                };
                let at = names.iter().position(|n| n == name).unwrap_or_else(|| {
                    names.push(name.to_owned());
                    names.len() - 1
                });
                Some((at, conversion))
            })
            .collect();
        Self {
            names: names.into(),
            targets,
        }
    }

    fn row(&self, source: &rusqlite::Row<'_>) -> Result<Row> {
        let mut cells = vec![Cell::Null; self.names.len()];
        for (index, target) in self.targets.iter().enumerate() {
            let value = source.get_ref(index)?;
            // An integer beyond the safe range fails the row even in an omitted column.
            let number = match value {
                ValueRef::Integer(i) => Some(safe_integer(i)?),
                _ => None,
            };
            if let Some((at, conversion)) = target {
                cells[*at] = convert(value, number, *conversion)?;
            }
        }
        Ok(Row {
            names: self.names.clone(),
            cells,
        })
    }
}

fn convert(value: ValueRef<'_>, integer: Option<f64>, conversion: Conversion) -> Result<Cell> {
    let cell = match value {
        ValueRef::Null => return Ok(Cell::Null),
        ValueRef::Integer(_) => Cell::Number(integer.unwrap_or_default()),
        ValueRef::Real(x) => Cell::Number(x),
        ValueRef::Text(t) => Cell::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Cell::Blob(b.to_vec()),
    };
    Ok(match conversion {
        Conversion::Keep => cell,
        Conversion::Bool => Cell::Bool(match &cell {
            Cell::Number(x) => *x != 0.0 && !x.is_nan(),
            Cell::Text(text) => !text.is_empty(),
            _ => true,
        }),
        Conversion::Json => match cell {
            Cell::Text(text) => match hub_js::parse(&text) {
                Ok(parsed) => Cell::Json(parsed),
                Err(error @ hub_js::Error::Depth) => Cell::Unreadable(error),
                Err(error) => return Err(error.into()),
            },
            Cell::Number(x) => Cell::Json(JsValue::Number(x)),
            other => other,
        },
    })
}

pub struct Engine {
    connection: Connection,
    vectors: Vectors,
    next_vector: Counter<i64>,
}

impl Engine {
    pub fn open(file: &Path, role: Role, busy_timeout: Duration) -> Result<Self> {
        let mut flags = OpenFlags::default();
        if role == Role::Maintenance {
            flags.remove(OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE);
            flags.insert(OpenFlags::SQLITE_OPEN_READ_ONLY);
        }
        let connection = Connection::open_with_flags(file, flags)?;
        connection.busy_timeout(busy_timeout)?;
        // `node:sqlite` rejects double-quoted string literals.
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)?;
        connection.execute_batch("PRAGMA foreign_keys=ON")?;
        connection.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
        let vectors = Vectors::default();
        functions::register(&connection, &vectors)?;
        let engine = Self {
            connection,
            vectors,
            next_vector: Counter::new(1),
        };
        match role {
            Role::Writer => engine.promote_to_writer()?,
            Role::Reader => engine.restrict(-8192, 67_108_864)?,
            Role::Maintenance => engine.restrict(-2048, 0)?,
            Role::Probe => {}
        }
        Ok(engine)
    }

    fn restrict(&self, cache: i32, mmap: i64) -> Result<()> {
        self.exec(&format!(
            "PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size={cache}; \
             PRAGMA mmap_size={mmap}; PRAGMA query_only=ON"
        ))
    }

    pub fn promote_to_writer(&self) -> Result<()> {
        self.exec(
            "PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384; \
             PRAGMA mmap_size=67108864",
        )?;
        self.exec("PRAGMA journal_mode=WAL")
    }

    /// The connection itself, for the SQLite backup and interrupt interfaces.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn exec(&self, sql: &str) -> Result<()> {
        Ok(self.connection.execute_batch(sql)?)
    }

    /// Binds `$n` by name; positions the statement does not use are ignored.
    fn bind(&self, statement: &mut CachedStatement<'_>, params: &[Param]) -> Result<Vec<i64>> {
        let mut tokens = Vec::new();
        for (index, param) in params.iter().enumerate() {
            let Some(at) = statement.parameter_index(&format!("${}", index + 1))? else {
                continue;
            };
            match param {
                Param::Null => statement.raw_bind_parameter(at, rusqlite::types::Null)?,
                Param::Bool(b) => statement.raw_bind_parameter(at, f64::from(u8::from(*b)))?,
                Param::Integer(i) => statement.raw_bind_parameter(at, i)?,
                Param::Number(x) => statement.raw_bind_parameter(at, x)?,
                Param::Text(text) => statement.raw_bind_parameter(at, text)?,
                Param::Blob(bytes) => statement.raw_bind_parameter(at, bytes)?,
                Param::Json(value) => statement.raw_bind_parameter(at, hub_js::stringify(value))?,
                Param::Vector(values) => {
                    let token = self.next_vector.get();
                    self.next_vector.set(token + 1);
                    locked(&self.vectors).insert(token, Arc::new(values.clone()));
                    tokens.push(token);
                    statement.raw_bind_parameter(at, token as f64)?;
                }
            }
        }
        Ok(tokens)
    }

    /// Runs `body` with a bound statement and releases its query vectors.
    fn with_statement<T>(
        &self,
        sql: &str,
        params: &[Param],
        body: impl FnOnce(&mut CachedStatement<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut statement = self.connection.prepare_cached(sql)?;
        statement.clear_bindings();
        let tokens = self.bind(&mut statement, params);
        let result = match &tokens {
            Ok(_) => body(&mut statement),
            Err(error) => Err(Error::rejected(error.to_string())),
        };
        let mut vectors = locked(&self.vectors);
        for token in tokens.unwrap_or_default() {
            vectors.remove(&token);
        }
        result
    }

    pub fn query(&self, sql: &str, params: &[Param]) -> Result<Vec<Row>> {
        let mut all = Vec::new();
        self.batches(sql, params, usize::MAX, |rows| {
            all = rows;
            Ok(())
        })?;
        Ok(all)
    }

    /// Streams the result in groups of at most `size` rows over a single statement.
    pub fn batches(
        &self,
        sql: &str,
        params: &[Param],
        size: usize,
        mut each: impl FnMut(Vec<Row>) -> Result<()>,
    ) -> Result<()> {
        self.with_statement(sql, params, |statement| {
            if statement.column_count() == 0 {
                statement.raw_execute()?;
                return Ok(());
            }
            let mut rows = statement.raw_query();
            let mut plan = None;
            let mut batch = Vec::new();
            while let Some(source) = rows.next()? {
                // Read after the first step, which re-prepares a statement left stale by DDL.
                let plan = plan.get_or_insert_with(|| Plan::new(source.as_ref()));
                batch.push(plan.row(source)?);
                if batch.len() >= size {
                    each(std::mem::take(&mut batch))?;
                }
            }
            if !batch.is_empty() {
                each(batch)?;
            }
            Ok(())
        })
    }

    /// Runs one statement for every parameter list; the caller provides the transaction.
    pub fn many(&self, sql: &str, rows: &[Vec<Param>]) -> Result<usize> {
        for params in rows {
            self.query(sql, params)?;
        }
        Ok(rows.len())
    }
}
