//! Writer and reader threads, transactions, hooks and suspension over synthetic files.

#![allow(clippy::unwrap_used, clippy::panic)]

use hub_store::locks::{LockOptions, acquire_file_locks};
use hub_store::{Database, DatabaseOptions, Error, Param};
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::Duration;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("hub-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(std::fs::canonicalize(path).unwrap())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn count(database: &Database) -> f64 {
    database
        .query(
            "SELECT count(*) AS n FROM settings WHERE key LIKE 'k%'",
            vec![],
        )
        .wait()
        .unwrap()[0]
        .number("n")
        .unwrap()
}

const INSERT: &str = "INSERT INTO settings(key,value) VALUES($1,'{}')";

fn open(scratch: &Scratch) -> Database {
    let file = scratch.0.join("memory-v1.sqlite");
    Database::open(&file, DatabaseOptions::default()).unwrap()
}

#[test]
fn transactions_savepoints_and_hooks() {
    let scratch = Scratch::new();
    let database = open(&scratch);
    let (sent, hooks) = channel();
    let outer = sent.clone();
    database
        .write(move |tx| {
            tx.query(INSERT, &["k1".into()])?;
            let kept = outer.clone();
            tx.after_commit(move || kept.send("outer").unwrap());
            let dropped = outer.clone();
            let failed: Result<(), Error> = tx.savepoint(|tx| {
                tx.query(INSERT, &["k2".into()])?;
                tx.after_commit(move || dropped.send("inner").unwrap());
                Err(Error::rejected("stop"))
            });
            assert!(failed.is_err());
            Ok(())
        })
        .wait()
        .unwrap();
    assert_eq!(hooks.try_iter().collect::<Vec<_>>(), ["outer"]);
    assert_eq!(count(&database), 1.0);

    let failed: Result<(), Error> = database
        .write(move |tx| {
            tx.query(INSERT, &["k3".into()])?;
            tx.after_commit(move || sent.send("rolled back").unwrap());
            Err(Error::rejected("stop"))
        })
        .wait();
    assert_eq!(failed.unwrap_err().to_string(), "stop");
    assert!(hooks.try_iter().next().is_none());
    assert_eq!(count(&database), 1.0);
    database.close();
}

#[test]
fn reentry_and_panics_leave_the_writer_usable() {
    let scratch = Scratch::new();
    let database = open(&scratch);
    let again = database.clone();
    database
        .write(move |_| {
            let nested = again.query("SELECT 1", vec![]).wait();
            assert_eq!(nested.unwrap_err().to_string(), "database_reentrant");
            Ok(())
        })
        .wait()
        .unwrap();
    let failed: Result<(), Error> = database
        .write(|tx| {
            tx.query(INSERT, &["k1".into()])?;
            panic!("job");
        })
        .wait();
    assert_eq!(failed.unwrap_err().to_string(), "database_job_panicked");
    assert_eq!(count(&database), 0.0);
    database.close();
    let error = database.query("SELECT 1", vec![]).wait().unwrap_err();
    assert_eq!(error.to_string(), "La base de memoria se cerró");
}

#[test]
fn readers_do_not_write_and_see_committed_rows() {
    let scratch = Scratch::new();
    let database = open(&scratch);
    let writing = database
        .query_reader(INSERT, vec![Param::from("k1")])
        .wait();
    assert_eq!(writing.unwrap_err().sqlite_code(), Some(8));
    let slow = database.read(|tx| {
        std::thread::sleep(Duration::from_millis(100));
        tx.query("SELECT 1", &[])
    });
    database.query(INSERT, vec!["k1".into()]).wait().unwrap();
    assert_eq!(count(&database), 1.0);
    slow.wait().unwrap();
    let copy = scratch.0.join("copy.sqlite");
    database.snapshot(&copy).wait().unwrap();
    assert!(copy.metadata().unwrap().len() > 0);
    assert_eq!(database.with_originals(|| Ok(7)).unwrap(), 7);
    database.close();
}

#[test]
fn exclusive_owner_suspends_and_resumes_the_database() {
    let scratch = Scratch::new();
    let database = open(&scratch);
    database.query(INSERT, vec!["k1".into()]).wait().unwrap();
    let files = [database.file().to_path_buf()];
    let held =
        acquire_file_locks(&files, LockOptions::with_timeout(Duration::from_secs(2))).unwrap();
    let error = database.query("SELECT 1", vec![]).wait().unwrap_err();
    assert_eq!(
        (error.status(), error.to_string()),
        (503, "database_admission_closed".into())
    );
    held.release().unwrap();
    assert_eq!(count(&database), 1.0);
    database.close();
}

#[test]
fn private_memory_database() {
    let database = Database::open(":memory:".as_ref(), DatabaseOptions::default()).unwrap();
    database.query(INSERT, vec!["k1".into()]).wait().unwrap();
    assert_eq!(count(&database), 1.0);
}

#[test]
fn a_cell_nested_too_deeply_fails_alone_and_travels_as_text() {
    let scratch = Scratch::new();
    let database = open(&scratch);
    let deep = format!(
        "{}{}",
        "[".repeat(hub_js::MAX_DEPTH + 1),
        "]".repeat(hub_js::MAX_DEPTH + 1)
    );
    let text = deep.clone();
    database
        .write(move |tx| {
            for (key, value) in [("k1", "{}"), ("k2", text.as_str()), ("k3", "[1]")] {
                tx.query(
                    "INSERT INTO settings(key,value) VALUES($1,$2)",
                    &[key.into(), Param::Text(value.to_owned())],
                )?;
            }
            Ok(())
        })
        .wait()
        .unwrap();
    let rows = database
        .query(
            "SELECT key, value AS \"value:json\", CAST(value AS TEXT) AS raw FROM settings \
             WHERE key LIKE 'k%' ORDER BY key",
            vec![],
        )
        .wait()
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows[0].json("value").is_ok());
    assert!(rows[1].json("value").is_err());
    assert_eq!(rows[1].text("raw"), Some(deep.as_str()));
    assert!(rows[2].json("value").is_ok());
}

#[cfg(unix)]
#[test]
fn physical_paths_follow_links_and_keep_the_given_case() {
    let scratch = Scratch::new();
    std::fs::create_dir(scratch.0.join("Data")).unwrap();
    std::os::unix::fs::symlink("Data", scratch.0.join("Link")).unwrap();
    std::fs::write(scratch.0.join("Data/File.db"), b"").unwrap();
    let through_link = hub_store::paths::physical_database_path(&scratch.0.join("Link/File.db"));
    assert_eq!(through_link.unwrap(), scratch.0.join("Data/File.db"));
    // The other spelling only resolves on a volume that ignores case.
    if scratch.0.join("data/file.db").exists() {
        let other = hub_store::paths::physical_database_path(&scratch.0.join("data/file.db"));
        assert_eq!(other.unwrap(), scratch.0.join("data/file.db"));
    }
}
