//! A connection that holds the shared data lock while it is open.

use crate::locks::{LockOptions, SharedLock, acquire_shared_lock};
use crate::paths::{
    FileIdentity, database_file_identity, database_lock_path, physical_database_path,
    verify_database_identity,
};
use crate::restore::restore_state_block;
use crate::{Error, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

/// Shared data lock of a database that no pending restore blocks.
pub fn acquire_data_open_permit(file: &Path) -> Result<SharedLock> {
    let lease = acquire_shared_lock(&database_lock_path(file)?, LockOptions::default())?;
    match restore_state_block(file)? {
        Some(reason) => Err(Error::rejected(format!("restore_open_blocked:{reason}"))),
        None => Ok(lease),
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GateOptions {
    pub read_only: bool,
    pub busy_timeout: Duration,
}

fn connect(path: &Path, options: GateOptions) -> Result<Connection> {
    let flags = if options.read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::default()
    };
    let connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(options.busy_timeout)?;
    // `DatabaseSync` enforces foreign keys and rejects double-quoted string literals.
    connection.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
    connection.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)?;
    connection.execute_batch("PRAGMA foreign_keys=ON")?;
    Ok(connection)
}

#[derive(Debug)]
pub struct GatedDatabase {
    identity: FileIdentity,
    options: GateOptions,
    // Declared before the lease so that drop closes the connection first.
    connection: Option<Connection>,
    lease: Option<SharedLock>,
}

impl GatedDatabase {
    pub fn open(file: &Path, options: GateOptions) -> Result<Self> {
        let expected = physical_database_path(file)?;
        let lease = acquire_data_open_permit(&expected)?;
        let connection = connect(&expected, options)?;
        let identity = database_file_identity(&expected)?;
        if identity.path != expected {
            return Err(Error::rejected("database_identity_changed"));
        }
        Ok(Self {
            identity,
            options,
            connection: Some(connection),
            lease: Some(lease),
        })
    }

    pub fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    pub fn connection(&self) -> Result<&Connection> {
        self.connection
            .as_ref()
            .ok_or_else(|| Error::unavailable("database_suspended"))
    }

    /// Closes the connection and then gives the lease back.
    pub fn release(&mut self) -> Result<()> {
        if self.lease.is_none() {
            return Err(Error::rejected("snapshot_lock_already_released"));
        }
        if let Some(connection) = self.connection.take()
            && let Err((connection, error)) = connection.close()
        {
            self.connection = Some(connection);
            return Err(error.into());
        }
        self.lease = None;
        Ok(())
    }

    /// Opens the same file again; a replaced file is refused.
    pub fn reopen(&mut self) -> Result<&Connection> {
        verify_database_identity(&self.identity)?;
        if self.lease.is_none() {
            self.lease = Some(acquire_data_open_permit(&self.identity.path)?);
        }
        if self.connection.is_none() {
            let connection = connect(&self.identity.path, self.options)?;
            verify_database_identity(&self.identity)?;
            self.connection = Some(connection);
        }
        self.connection()
    }
}
