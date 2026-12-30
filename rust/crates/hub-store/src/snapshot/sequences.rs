//! Raises the sequences of a restored memory to the floor of [`crate::sequences`].

use crate::sequences::{Log, MAX_SAFE};
use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

fn has_table(database: &Connection, name: &str) -> Result<bool> {
    Ok(database
        .query_row(
            "SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1",
            [name],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub(super) fn checkpoint(database: &Connection) -> Result<()> {
    let busy: i64 = database.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    if busy != 0 {
        return Err(Error::rejected("snapshot_restore_checkpoint_busy"));
    }
    Ok(())
}

fn raise(database: &Connection, floor: [i64; 2]) -> Result<()> {
    if !has_table(database, "sqlite_sequence")? {
        return Ok(());
    }
    let tracked = has_table(database, "p2p_sequence_state")?;
    for (portable, table) in floor.into_iter().zip(Log::ALL.map(Log::table)) {
        let stored: i64 = if tracked {
            database
                .query_row(
                    &format!("SELECT {table}_seq FROM p2p_sequence_state WHERE id=1"),
                    [],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten()
                .unwrap_or(0)
        } else {
            0
        };
        let desired = [stored, portable]
            .into_iter()
            .filter(|seq| *seq <= MAX_SAFE)
            .max()
            .unwrap_or(0);
        if desired <= 0 {
            continue;
        }
        let last: i64 = database.query_row(
            &format!("SELECT COALESCE(MAX(seq),0) FROM {table}"),
            [],
            |row| row.get(0),
        )?;
        let target = desired.max(last);
        let existing: Option<i64> = database
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name=?1",
                [table],
                |row| row.get(0),
            )
            .optional()?;
        match existing {
            Some(seq) if seq < target => database.execute(
                "UPDATE sqlite_sequence SET seq=?1 WHERE name=?2",
                params![target, table],
            )?,
            Some(_) => 0,
            None => database.execute(
                "INSERT INTO sqlite_sequence(name,seq) VALUES(?1,?2)",
                params![table, target],
            )?,
        };
    }
    Ok(())
}

/// `applySequenceFloor` on a private copy of the memory database.
pub(super) fn apply_sequence_floor(path: &Path, floor: [i64; 2]) -> Result<()> {
    let database = Connection::open(path)?;
    let raised = raise(&database, floor);
    checkpoint(&database)?;
    raised
}
