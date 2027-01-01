//! What one gateway does with the outbox folder it shares. Nothing here reaches a server.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hub_gateway::memory_outbox::MemoryOutbox;
use hub_gateway::policy::SnapshotView;
use hub_gateway::runtime::{ConnectionPool, PoolOptions};
use serde_json::{Value, json};

const MINUTE: u64 = 60_000;

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "hub-outbox-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// A delivery named after one digit, with `extra` over what every one carries.
    fn put(&self, digit: u8, extra: &Value) -> PathBuf {
        let id = format!("{digit}0000000-0000-4000-8000-000000000000");
        let mut entry = json!({
            "operation": "finish_notes", "args": {}, "meta": {}, "id": id, "attempts": 0,
            "available_at": 0,
        });
        for (key, value) in extra.as_object().unwrap() {
            entry[key] = value.clone();
        }
        let path = self.path().join(format!("{id}.json"));
        std::fs::write(&path, entry.to_string()).unwrap();
        path
    }

    /// Its lock, as another process leaves it.
    fn lock(&self, entry: &Path, pid: Option<&str>) -> PathBuf {
        let lock = PathBuf::from(format!("{}.lock", entry.display()));
        std::fs::create_dir(&lock).unwrap();
        if let Some(pid) = pid {
            std::fs::write(lock.join("pid"), pid).unwrap();
        }
        lock
    }

    /// One pass of a gateway that has just started.
    async fn flush(&self, view: &Arc<SnapshotView>) {
        pass(&MemoryOutbox::new(self.path()), view).await;
    }
}

async fn pass(outbox: &MemoryOutbox, view: &Arc<SnapshotView>) {
    let pool = ConnectionPool::new(HashMap::new(), PoolOptions::default());
    outbox.flush(|| Arc::clone(view), &pool).await;
}

/// A policy with a memory that cannot be reached, or without one.
fn policy(hash: &str, memory: bool) -> Arc<SnapshotView> {
    let servers = if memory {
        json!([{
            "id": "m", "slug": "hub", "transport": "http",
            "url": "http://127.0.0.1:9/api/memory/mcp",
            "tools": [{ "id": "n", "name": "finish_notes", "exposed_name": "memory_finish_notes", "definition_hash": "d" }],
        }])
    } else {
        json!([])
    };
    Arc::new(
        SnapshotView::from_snapshot(&json!({
            "agent_instance_id": "agent-1", "cli_kind": "claude_code", "snapshot_hash": hash,
            "skills": [], "denied": [], "servers": servers,
        }))
        .unwrap(),
    )
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn backdate(folder: &Path, by: Duration) {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS, without which no folder opens.
        options.access_mode(0x100).custom_flags(0x0200_0000);
    }
    let times = std::fs::FileTimes::new().set_modified(SystemTime::now() - by);
    options.open(folder).unwrap().set_times(times).unwrap();
}

#[tokio::test]
async fn a_lock_whose_owner_left_no_pid_is_released() {
    for pid in [None, Some(""), Some("0"), Some("sin número")] {
        let folder = Folder::new();
        let entry = folder.put(1, &json!({}));
        let lock = folder.lock(&entry, pid);
        folder.flush(&policy("one", true)).await;
        assert!(lock.exists(), "{pid:?}: it may be about to write it");
        backdate(&lock, Duration::from_secs(61));
        folder.flush(&policy("one", true)).await;
        assert!(!lock.exists(), "{pid:?}");
        assert_eq!(read(&entry)["attempts"], 0, "{pid:?}");
        folder.flush(&policy("one", true)).await;
        assert_eq!(read(&entry)["attempts"], 1, "{pid:?}");
    }
}

#[tokio::test]
async fn what_is_not_due_leaves_the_folder_alone() {
    let folder = Folder::new();
    let later = now_ms() + 10 * MINUTE;
    let failed = folder.put(1, &json!({ "available_at": later, "attempts": 3 }));
    let blocked = folder.put(2, &json!({ "available_at": later, "blocked_hash": "one" }));
    let before = [read(&failed), read(&blocked)];
    backdate(folder.path(), Duration::from_secs(3600));
    let date = || {
        std::fs::metadata(folder.path())
            .unwrap()
            .modified()
            .unwrap()
    };
    let at = date();
    folder.flush(&policy("one", true)).await;
    assert_eq!(date(), at);
    assert_eq!([read(&failed), read(&blocked)], before);

    // Another policy may allow what the earlier one blocked, and changes nothing of the other.
    folder.flush(&policy("two", true)).await;
    assert_eq!(read(&failed), before[0]);
    assert_eq!(read(&blocked)["attempts"], 1);
    assert_eq!(read(&blocked).get("blocked_hash"), None);
}

#[tokio::test]
async fn a_taken_lock_delays_only_its_delivery() {
    let folder = Folder::new();
    let taken = folder.put(1, &json!({}));
    let free = folder.put(2, &json!({}));
    let lock = folder.lock(&taken, Some(&std::process::id().to_string()));
    let outbox = MemoryOutbox::new(folder.path());
    let view = policy("one", true);
    for (looks, wait) in [1000, 2000].into_iter().enumerate() {
        let began = now_ms();
        pass(&outbox, &view).await;
        assert!(lock.exists());
        assert_eq!(read(&taken)["attempts"], 0);
        assert_eq!(read(&free)["attempts"], looks + 1);
        let next = outbox.next_available().unwrap();
        assert!(next >= began + wait, "{next} {began}");
        assert!(next <= now_ms() + wait, "{next}");
        folder.put(2, &json!({ "attempts": looks + 1 }));
        tokio::time::sleep(Duration::from_millis(wait + 50)).await;
    }
    std::fs::remove_dir_all(&lock).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    pass(&outbox, &view).await;
    assert_eq!(read(&taken)["attempts"], 1);
}

#[tokio::test]
async fn what_never_arrives_is_tried_less_often() {
    let folder = Folder::new();
    let wait = |entry: &Path, began: u64| {
        let at = read(entry)["available_at"].as_u64().unwrap();
        // To the second: the passes take some milliseconds.
        (at - began) / 1000
    };
    for (attempts, seconds) in [
        (0, 5),
        (1, 10),
        (6, 300),
        (19, 300),
        (20, 3600),
        (12_000, 3600),
    ] {
        let entry = folder.put(1, &json!({ "attempts": attempts }));
        let began = now_ms();
        folder.flush(&policy("one", true)).await;
        assert_eq!(read(&entry)["attempts"], attempts + 1);
        assert_eq!(wait(&entry, began), seconds, "{attempts}");
    }

    let mut entry = folder.put(1, &json!({}));
    for (hash, minutes) in [
        ("one", 5),
        ("one", 10),
        ("one", 20),
        ("one", 40),
        ("one", 60),
        ("one", 60),
        ("two", 5),
    ] {
        let began = now_ms();
        folder.flush(&policy(hash, false)).await;
        let blocked = read(&entry);
        assert_eq!(blocked["blocked_hash"], hash);
        assert_eq!(wait(&entry, began), minutes * 60, "{hash}");
        let due = json!({ "blocked_hash": hash, "blocked_for": blocked["blocked_for"] });
        entry = folder.put(1, &due);
    }
}
