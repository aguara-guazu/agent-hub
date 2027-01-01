//! Lock protocol and restore gate over synthetic directories.
//!
//! The `lock_child` test is the other process: it only acts when `HUB_LOCK_CHILD` is set.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stdout)]

use hub_store::database_files;
use hub_store::gate::{GateOptions, GatedDatabase};
use hub_store::locks::{
    Admission, DataHandleProvider, LockOptions, LockProbe, acquire_file_lock, acquire_file_locks,
    acquire_shared_lock, admission_for_lock, data_lock_paths, lock_owner, lock_owner_alive,
    probe_lock_state, register_data_handle_provider,
};
use hub_store::paths::database_lock_path;
use hub_store::restore::{clear_restore_markers, restore_state_block, write_restore_markers};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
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

fn short() -> LockOptions {
    LockOptions::with_timeout(Duration::from_millis(150))
}

fn code<T>(result: hub_store::Result<T>) -> String {
    match result {
        Ok(_) => "acquired".into(),
        Err(error) => error.to_string(),
    }
}

#[test]
fn lock_child() {
    let Ok(request) = std::env::var("HUB_LOCK_CHILD") else {
        return;
    };
    let (mode, path) = request.split_once(':').unwrap();
    if mode == "try" {
        let free = acquire_file_lock(Path::new(path), LockOptions::with_timeout(Duration::ZERO));
        println!("\n{}", if free.is_ok() { "FREE" } else { "TAKEN" });
        return;
    }
    let held: Box<dyn std::any::Any> = match mode {
        "shared" => Box::new(acquire_shared_lock(Path::new(path), short()).unwrap()),
        _ => Box::new(acquire_file_lock(Path::new(path), short()).unwrap()),
    };
    println!("\nACQUIRED");
    let mut rest = String::new();
    std::io::stdin().read_to_string(&mut rest).unwrap();
    drop(held);
}

fn child(mode: &str, path: &Path) -> Child {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["lock_child", "--exact", "--nocapture"])
        .env("HUB_LOCK_CHILD", format!("{mode}:{}", path.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.map_while(Result::ok).any(|line| line == "ACQUIRED"));
    child
}

#[test]
fn holders_of_one_process() {
    let scratch = Scratch::new();
    let path = scratch.0.join(".agenthub.lock");
    let first = acquire_shared_lock(&path, short()).unwrap();
    let second = acquire_shared_lock(&path, short()).unwrap();
    assert_eq!(
        code(acquire_file_lock(&path, short())),
        "snapshot_lock_timeout"
    );
    drop(first);
    assert_eq!(probe_lock_state(&path, true).unwrap(), LockProbe::Held);
    drop(second);
    assert_eq!(probe_lock_state(&path, true).unwrap(), LockProbe::Free);

    let exclusive = acquire_file_lock(&path, short()).unwrap();
    assert_eq!(lock_owner(&path).unwrap().pid, std::process::id());
    assert_eq!(lock_owner_alive(&path), Some(true));
    assert_eq!(
        code(acquire_file_lock(&path, short())),
        "snapshot_lock_reentrant"
    );
    assert_eq!(
        code(acquire_shared_lock(&path, short())),
        "snapshot_lock_timeout"
    );
    drop(exclusive);
    assert!(!path.exists());
    assert_eq!(code(acquire_shared_lock(&path, short())), "acquired");
}

#[test]
fn holders_of_another_process() {
    let scratch = Scratch::new();
    let path = scratch.0.join(".agenthub.lock");
    for (held, shared, exclusive) in [
        ("shared", "acquired", "snapshot_lock_timeout"),
        (
            "exclusive",
            "snapshot_lock_timeout",
            "snapshot_lock_timeout",
        ),
    ] {
        let mut other = child(held, &path);
        assert_eq!(code(acquire_shared_lock(&path, short())), shared, "{held}");
        assert_eq!(code(acquire_file_lock(&path, short())), exclusive, "{held}");
        assert_eq!(probe_lock_state(&path, false).unwrap(), LockProbe::Held);
        // Killed without releasing: the system frees the file lock.
        other.kill().unwrap();
        other.wait().unwrap();
        if held == "exclusive" {
            assert_eq!(lock_owner_alive(&path), Some(false));
        }
        assert_eq!(
            code(acquire_file_lock(&path, short())),
            "acquired",
            "{held}"
        );
    }
}

#[derive(Default)]
struct Recorder(Mutex<Vec<&'static str>>, AtomicUsize);

impl DataHandleProvider for Recorder {
    fn suspend(&self) -> hub_store::Result<bool> {
        self.0.lock().unwrap().push("suspend");
        Ok(true)
    }
    fn resume(&self) -> hub_store::Result<()> {
        self.0.lock().unwrap().push("resume");
        Ok(())
    }
    fn restart_required(&self) {
        self.1.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn providers_and_restore_markers() {
    let scratch = Scratch::new();
    let file = scratch.0.join("memory-v1.sqlite");
    let lock = database_lock_path(&file).unwrap();
    let provider = Arc::new(Recorder::default());
    let registration = register_data_handle_provider(&lock, provider.clone()).unwrap();

    let held = acquire_file_locks(std::slice::from_ref(&file), short()).unwrap();
    assert_eq!(admission_for_lock(&lock).unwrap(), Admission::Closing);
    assert_eq!(
        code(acquire_shared_lock(&lock, short())),
        "database_admission_closed"
    );
    held.release().unwrap();
    assert_eq!(admission_for_lock(&lock).unwrap(), Admission::Open);
    assert_eq!(*provider.0.lock().unwrap(), ["suspend", "resume"]);

    let held = acquire_file_locks(std::slice::from_ref(&file), short()).unwrap();
    let files = [file.clone()];
    write_restore_markers(&files, "journal.json", "g1").unwrap();
    held.release().unwrap();
    assert_eq!(provider.1.load(Ordering::Relaxed), 1);
    assert_eq!(
        code(acquire_shared_lock(&lock, short())),
        "restart_required"
    );
    assert_eq!(
        restore_state_block(&file).unwrap().as_deref(),
        Some("restore_pending")
    );
    clear_restore_markers(&files, "g2").unwrap();
    assert!(restore_state_block(&file).unwrap().is_some());
    clear_restore_markers(&files, "g1").unwrap();
    assert_eq!(restore_state_block(&file).unwrap(), None);
    // A marker holding only its generation is cleared too.
    let marker = hub_store::restore::restore_marker_path(&file).unwrap();
    std::fs::write(&marker, r#"{"generation":"g3"}"#).unwrap();
    clear_restore_markers(&files, "g3").unwrap();
    assert!(!marker.exists());
    drop(registration);
}

#[test]
fn journal_states_block_the_gate() {
    let scratch = Scratch::new();
    let file = scratch.0.join("memory-v1.sqlite");
    let backups = scratch.0.join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let journal = backups.join("journal.json");
    for (content, reason) in [
        (
            r#"{"state":"restoring","generation":"a"}"#,
            Some("restoring"),
        ),
        (r#"{"state":"restore_complete","generation":"a"}"#, None),
        (
            r#"{"state":"staging","restore_intents":[]}"#,
            Some("intent_pending"),
        ),
        (r#"{"generation":"a"}"#, Some("journal_invalid")),
        ("{", Some("journal_invalid")),
    ] {
        std::fs::write(&journal, content).unwrap();
        assert_eq!(
            restore_state_block(&file).unwrap().as_deref(),
            reason,
            "{content}"
        );
    }
    std::fs::remove_file(&journal).unwrap();
    for (name, reason) in [
        (".rollback-a", "restore_orphan_rollback"),
        (".restore-a", "restore_orphan_staging"),
        (".final-a", "restore_final_pending"),
    ] {
        std::fs::create_dir(backups.join(name)).unwrap();
        assert_eq!(restore_state_block(&file).unwrap().as_deref(), Some(reason));
        let error = GatedDatabase::open(&file, GateOptions::default()).unwrap_err();
        assert_eq!(error.to_string(), format!("restore_open_blocked:{reason}"));
        std::fs::remove_dir(backups.join(name)).unwrap();
    }
    let mut gated = GatedDatabase::open(&file, GateOptions::default()).unwrap();
    let lock = database_lock_path(&file).unwrap();
    assert_eq!(
        code(acquire_file_lock(&lock, short())),
        "snapshot_lock_timeout"
    );
    gated.release().unwrap();
    assert_eq!(code(acquire_file_lock(&lock, short())), "acquired");
    gated.reopen().unwrap();
}

fn free_for_another_process(path: &Path) -> bool {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["lock_child", "--exact", "--nocapture"])
        .env("HUB_LOCK_CHILD", format!("try:{}", path.display()))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("FREE") || text.contains("TAKEN"), "{text}");
    text.contains("FREE")
}

#[test]
fn probing_never_drops_a_lock_of_another_thread() {
    let scratch = Scratch::new();
    let path = scratch.0.join(".agenthub.lock");
    drop(acquire_file_lock(&path, short()).unwrap());
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    probe_lock_state(&path, false).unwrap();
                }
            });
        }
        let mut lost = 0;
        for _ in 0..80 {
            let held = acquire_shared_lock(&path, LockOptions::default()).unwrap();
            std::thread::sleep(Duration::from_millis(2));
            lost += usize::from(free_for_another_process(&path));
            drop(held);
        }
        done.store(true, Ordering::Relaxed);
        assert_eq!(lost, 0);
    });
}

#[test]
fn concurrent_probes_of_a_free_lock_answer_free() {
    let scratch = Scratch::new();
    let path = scratch.0.join(".agenthub.lock");
    drop(acquire_file_lock(&path, short()).unwrap());
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..100 {
                    assert_eq!(probe_lock_state(&path, false).unwrap(), LockProbe::Free);
                }
            });
        }
    });
}

/// Directory names whose text order differs from their component order, with a supplementary
/// character and one of the private use area, which UTF-8 and UTF-16 order differently.
#[test]
fn several_locks_are_taken_in_the_order_of_the_reference() {
    let scratch = Scratch::new();
    let names = ["memory", "memory-2", "memory 2", "\u{e000}", "\u{1f600}"];
    let files: Vec<PathBuf> = names
        .iter()
        .map(|name| {
            std::fs::create_dir(scratch.0.join(name)).unwrap();
            scratch.0.join(name).join("memory-v1.sqlite")
        })
        .collect();
    let order: Vec<String> = data_lock_paths(&files)
        .unwrap()
        .iter()
        .map(|lock| {
            let directory = lock.parent().unwrap().file_name().unwrap();
            directory.to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(
        order,
        ["memory 2", "memory-2", "memory", "\u{1f600}", "\u{e000}"]
    );
}

/// Size, copy and hash of a database while this process holds its data lock.
#[test]
fn file_operations_keep_the_lock_of_this_process() {
    let scratch = Scratch::new();
    let file = scratch.0.join("memory-v1.sqlite");
    let live = rusqlite::Connection::open(&file).unwrap();
    live.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x); INSERT INTO t VALUES(1);")
        .unwrap();
    let lock = database_lock_path(&file).unwrap();
    let held = acquire_shared_lock(&lock, short()).unwrap();
    assert!(database_files::exists(&file).unwrap());
    assert!(database_files::size(&file).unwrap() > 0);
    let target = scratch.0.join("copy.sqlite");
    database_files::copy(&file, &target).unwrap();
    let copied: i64 = rusqlite::Connection::open(&target)
        .unwrap()
        .query_row("SELECT x FROM t", [], |row| row.get(0))
        .unwrap();
    assert_eq!(copied, 1);
    assert_eq!(database_files::sha256(&file, &scratch.0).unwrap().len(), 64);
    let broken = scratch.0.join("broken.sqlite");
    std::fs::write(&broken, vec![7u8; 8192]).unwrap();
    let unfinished = scratch.0.join("unfinished.sqlite");
    assert!(database_files::copy(&broken, &unfinished).is_err());
    assert!(!unfinished.exists());

    // A copy taken while another thread writes finishes and is whole.
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (stop, file) = (stop.clone(), file.clone());
        thread::spawn(move || {
            let other = rusqlite::Connection::open(file).unwrap();
            other.busy_timeout(Duration::from_secs(5)).unwrap();
            while !stop.load(Ordering::SeqCst) {
                other
                    .execute("INSERT INTO t VALUES(zeroblob(4096))", [])
                    .unwrap();
            }
        })
    };
    thread::sleep(Duration::from_millis(200));
    let busy = scratch.0.join("busy.sqlite");
    database_files::copy(&file, &busy).unwrap();
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    let check: String = rusqlite::Connection::open(&busy)
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    assert!(!free_for_another_process(&lock));
    drop(held);
}

#[cfg(unix)]
#[test]
fn a_damaged_lock_database_is_mended() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let directory = std::env::temp_dir().join(format!("hub-store-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("data.lock");
    let lock = directory.join("data.lock.sqlite");
    let take = || acquire_file_lock(&path, LockOptions::default()).map(drop);
    take().unwrap();

    std::fs::write(&lock, b"not a database").unwrap();
    let inode = lock.metadata().unwrap().ino();
    take().unwrap();
    assert_eq!(lock.metadata().unwrap().ino(), inode);

    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o200)).unwrap();
    take().unwrap();
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    take().unwrap();
    assert!(lock.is_file());
    std::fs::remove_dir_all(directory).unwrap();
}
