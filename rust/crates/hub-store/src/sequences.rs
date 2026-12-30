//! Sequence numbers of the two event logs, as `sharing/sequences.ts` keeps them. What was ever
//! assigned is also written to `p2p-reservations.sqlite`, which a restore does not replace.

use crate::database::Transaction;
use crate::value::Param;
use crate::vault::Vault;
use crate::{Error, Result};
use hub_js::JsValue;
use rusqlite::{Connection, TransactionBehavior, params};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const MAX_SAFE: i64 = (1 << 53) - 1;

/// An event log whose `seq` is never to be assigned twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Log {
    SharedEvents,
    InterhubEvents,
}

impl Log {
    pub const ALL: [Self; 2] = [Self::SharedEvents, Self::InterhubEvents];

    /// Name of the table of the log, which is also its `kind` in the position tables.
    pub fn table(self) -> &'static str {
        match self {
            Self::SharedEvents => "shared_events",
            Self::InterhubEvents => "interhub_events",
        }
    }
}

/// A stored event whose sequence number is to be recorded.
#[derive(Debug, Clone, Copy)]
pub struct Stored<'a> {
    pub log: Log,
    pub signer: &'a str,
    pub at: &'a str,
    pub id: &'a str,
    pub origin_seq: Option<i64>,
}

pub(crate) fn safe(value: f64) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    (value.fract() == 0.0 && value.abs() <= MAX_SAFE as f64).then_some(value as i64)
}

/// `reservations`: one immediate transaction on the file, opened for this call.
fn reservations<T>(
    directory: &Path,
    action: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let mut database = Connection::open(directory.join("p2p-reservations.sqlite"))?;
    database.busy_timeout(Duration::from_secs(5))?;
    database.execute_batch(
        "PRAGMA synchronous=FULL;
         CREATE TABLE IF NOT EXISTS floors(kind TEXT PRIMARY KEY,seq INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS pending(kind TEXT,seq INTEGER,PRIMARY KEY(kind,seq));
         CREATE TABLE IF NOT EXISTS voided(kind TEXT,seq INTEGER,PRIMARY KEY(kind,seq));",
    )?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = action(&transaction)?;
    transaction.commit()?;
    Ok(result)
}

fn advance(database: &Connection, log: Log, seq: i64) -> Result<i64> {
    if !(0..=MAX_SAFE).contains(&seq) {
        return Err(Error::rejected("invalid_sequence_floor"));
    }
    database.execute(
        "INSERT INTO floors VALUES(?1,?2) ON CONFLICT(kind) DO UPDATE \
         SET seq=max(seq,excluded.seq) WHERE seq<excluded.seq",
        params![log.table(), seq],
    )?;
    let floor = "SELECT seq FROM floors WHERE kind=?1";
    Ok(database.query_row(floor, [log.table()], |row| row.get(0))?)
}

/// Drops the reservation of a number whose event is committed. A row left behind is dropped by
/// the next [`prepare`].
fn settle(directory: &Path, log: Log, seq: i64) -> Result<()> {
    reservations(directory, |database| {
        let delete = "DELETE FROM pending WHERE kind=?1 AND seq=?2";
        database.execute(delete, params![log.table(), seq])?;
        Ok(())
    })
}

fn settle_after_commit(sql: &Transaction<'_>, directory: PathBuf, log: Log, seq: i64) {
    sql.after_commit(move || {
        let _ = settle(&directory, log, seq);
    });
}

/// `sequenceFloor`: the floor of each log, in the order of [`Log::ALL`].
pub(crate) fn floor(vault: &Vault) -> Result<[i64; 2]> {
    let legacy = vault.read("p2p-sequence-floor")?;
    reservations(vault.directory(), |database| {
        let mut floor = [0; 2];
        for (slot, log) in floor.iter_mut().zip(Log::ALL) {
            let recorded = legacy
                .as_ref()
                .and_then(|value| value.expose().get("local_seq")?.get(log.table()));
            let seq = match recorded {
                None | Some(JsValue::Null) => Some(0),
                Some(JsValue::Number(x)) => safe(*x),
                Some(_) => None,
            }
            .ok_or_else(|| Error::rejected("invalid_sequence_floor"))?;
            *slot = advance(database, log, seq)?;
        }
        Ok(floor)
    })
}

fn integer(sql: &Transaction<'_>, query: &str, params: &[Param]) -> Result<Option<i64>> {
    let rows = sql.query(query, params)?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let seq = row.number("seq").and_then(safe);
    seq.map(Some)
        .ok_or_else(|| Error::rejected("invalid_sequence_floor"))
}

/// `prepareSequence`, to be called in the write transaction that is going to insert into `log`:
/// numbers reserved by writes that did not commit are voided, and the next one is past every
/// number ever assigned and past `initial`.
pub fn prepare(sql: &Transaction<'_>, directory: &Path, log: Log, initial: i64) -> Result<()> {
    let table = log.table();
    let highest = format!(
        "SELECT max(coalesce((SELECT seq FROM sqlite_sequence WHERE name=$1),0),
         coalesce((SELECT max(seq) FROM {table}),0),\
         coalesce((SELECT {table}_seq FROM p2p_sequence_state WHERE id=1),0)) AS seq"
    );
    let highest = integer(sql, &highest, &[table.into()])?.unwrap_or(0);
    let (floor, pending) = reservations(directory, |database| {
        let floor = advance(database, log, initial.max(highest))?;
        let mut statement = database.prepare("SELECT seq FROM pending WHERE kind=?1")?;
        let pending = statement
            .query_map([table], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((floor, pending))
    })?;
    for seq in pending {
        let found = format!("SELECT 1 FROM {table} WHERE seq=$1");
        if !sql.query(&found, &[Param::Integer(seq)])?.is_empty() {
            settle_after_commit(sql, directory.to_path_buf(), log, seq);
            continue;
        }
        reservations(directory, |database| {
            let void = "INSERT OR IGNORE INTO voided VALUES(?1,?2)";
            database.execute(void, params![table, seq])?;
            let delete = "DELETE FROM pending WHERE kind=?1 AND seq=?2";
            database.execute(delete, params![table, seq])?;
            Ok(())
        })?;
        sql.query(
            "INSERT OR IGNORE INTO p2p_voided VALUES($1,$2)",
            &[table.into(), Param::Integer(seq)],
        )?;
    }
    if floor > 0 {
        let named = [table.into(), Param::Integer(floor)];
        sql.query(
            "INSERT INTO sqlite_sequence(name,seq) SELECT $1,$2 WHERE NOT EXISTS\
             (SELECT 1 FROM sqlite_sequence WHERE name=$1)",
            &named,
        )?;
        sql.query(
            "UPDATE sqlite_sequence SET seq=$2 WHERE name=$1 AND seq<$2",
            &named,
        )?;
        let state = format!(
            "UPDATE p2p_sequence_state SET {table}_seq=$1,updated_at=now() \
             WHERE id=1 AND {table}_seq<$1"
        );
        sql.query(&state, &[Param::Integer(floor)])?;
    }
    Ok(())
}

/// `resumeSequences`, run when the memory is opened.
pub fn resume(sql: &Transaction<'_>, vault: &Vault) -> Result<()> {
    let floor = floor(vault)?;
    for (seq, log) in floor.into_iter().zip(Log::ALL) {
        prepare(sql, vault.directory(), log, seq)?;
        let orphans = format!(
            "DELETE FROM p2p_signer_positions WHERE kind=$1 AND NOT EXISTS\
             (SELECT 1 FROM {} WHERE id=event_id)",
            log.table()
        );
        sql.query(&orphans, &[log.table().into()])?;
    }
    let voided = reservations(vault.directory(), |database| {
        let mut statement = database.prepare("SELECT kind,seq FROM voided")?;
        let voided = statement
            .query_map([], |row| {
                Ok(vec![Param::Text(row.get(0)?), Param::Integer(row.get(1)?)])
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(voided)
    })?;
    if !voided.is_empty() {
        sql.many("INSERT OR IGNORE INTO p2p_voided VALUES($1,$2)", &voided)?;
    }
    Ok(())
}

/// `recordSequenceFloorFrom`, in the transaction that inserted the event.
pub fn record(sql: &Transaction<'_>, directory: &Path, event: Stored<'_>) -> Result<()> {
    let table = event.log.table();
    let row = format!("SELECT seq FROM {table} WHERE id=$1");
    let seq = integer(sql, &row, &[event.id.into()])?
        .ok_or_else(|| Error::rejected("missing_sequence_event"))?;
    reservations(directory, |database| {
        if advance(database, event.log, seq)? != seq {
            return Err(Error::rejected("sequence_reused"));
        }
        let reserve = "INSERT INTO pending VALUES(?1,?2)";
        database.execute(reserve, params![table, seq])?;
        Ok(())
    })?;
    settle_after_commit(sql, directory.to_path_buf(), event.log, seq);
    let state = format!(
        "UPDATE p2p_sequence_state SET {table}_seq=max({table}_seq,$1),updated_at=now() WHERE id=1"
    );
    sql.query(&state, &[Param::Integer(seq)])?;
    sql.query(
        "INSERT INTO p2p_signer_positions(signer,kind,origin_seq,at,event_id,updated_at)
         VALUES($1,$2,$3,$4,$5,now()) ON CONFLICT(signer,kind) DO UPDATE SET
         origin_seq=excluded.origin_seq,at=excluded.at,event_id=excluded.event_id,\
         updated_at=excluded.updated_at
         WHERE CASE WHEN origin_seq IS NOT NULL AND excluded.origin_seq IS NOT NULL \
         AND origin_seq<>excluded.origin_seq
         THEN excluded.origin_seq>origin_seq ELSE (excluded.at,excluded.event_id)>(at,event_id) END",
        &[
            event.signer.into(),
            table.into(),
            event.origin_seq.map(Param::Integer).into(),
            event.at.into(),
            event.id.into(),
        ],
    )?;
    Ok(())
}
