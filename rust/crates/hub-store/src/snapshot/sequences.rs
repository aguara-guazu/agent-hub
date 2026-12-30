//! The sequence floor a restored memory must respect, as `sharing/sequences.ts` keeps it.

use crate::vault::Vault;
use crate::{Error, Result};
use hub_js::JsValue;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::time::Duration;

const LOGS: [&str; 2] = ["shared_events", "interhub_events"];
const MAX_SAFE: i64 = (1 << 53) - 1;

fn safe(value: f64) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    (value.fract() == 0.0 && value.abs() <= MAX_SAFE as f64).then_some(value as i64)
}

/// Floor of each event log, recorded outside the restore set.
pub(super) fn sequence_floor(vault: &Vault) -> Result<[i64; 2]> {
    let legacy = vault.read("p2p-sequence-floor")?;
    let mut database = Connection::open(vault.directory().join("p2p-reservations.sqlite"))?;
    database.busy_timeout(Duration::from_secs(5))?;
    database.execute_batch(
        "PRAGMA synchronous=FULL;
         CREATE TABLE IF NOT EXISTS floors(kind TEXT PRIMARY KEY,seq INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS pending(kind TEXT,seq INTEGER,PRIMARY KEY(kind,seq));
         CREATE TABLE IF NOT EXISTS voided(kind TEXT,seq INTEGER,PRIMARY KEY(kind,seq));",
    )?;
    let transaction =
        database.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut floor = [0; 2];
    for (slot, kind) in floor.iter_mut().zip(LOGS) {
        let recorded = legacy
            .as_ref()
            .and_then(|value| value.expose().get("local_seq")?.get(kind));
        let seq = match recorded {
            None | Some(JsValue::Null) => Some(0),
            Some(JsValue::Number(x)) => safe(*x).filter(|seq| *seq >= 0),
            Some(_) => None,
        }
        .ok_or_else(|| Error::rejected("invalid_sequence_floor"))?;
        transaction.execute(
            "INSERT INTO floors VALUES(?1,?2) ON CONFLICT(kind) DO UPDATE \
             SET seq=max(seq,excluded.seq) WHERE seq<excluded.seq",
            params![kind, seq],
        )?;
        *slot = transaction.query_row("SELECT seq FROM floors WHERE kind=?1", [kind], |row| {
            row.get(0)
        })?;
    }
    transaction.commit()?;
    Ok(floor)
}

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
    for (portable, table) in floor.into_iter().zip(LOGS) {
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
