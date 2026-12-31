//! A copy of the data asks the recordings to stay still: nothing is given to the core from the
//! moment that it is confirmed until the copy ends.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;

use hub_store::locks::{self, ExclusiveLock, LockOptions, LockProbe};
use serde_json::json;

use super::delivery::{has, is_recording_id, read_json};
use super::meta::FILE;
use super::{Recordings, blocking};

const MARKER: &str = ".backup-pause-";

enum Pause {
    /// Who asked for it is no longer there.
    Over,
    Waits,
    Confirmed,
    /// It stays as it is, and nothing is given meanwhile.
    Doubtful(String),
}

struct Asked {
    generation: String,
    pause: Pause,
}

/// Whether the copy that a marker names still runs. The marker is not trusted: it has to name the
/// lock of that copy, in this memory, as it was when it was written.
fn read_pause(folder: &Path, memory: &Path, generation: &str) -> Pause {
    match authorize(folder, memory, generation) {
        Ok(LockProbe::Free) => Pause::Over,
        Ok(LockProbe::Unknown) => Pause::Doubtful("estado del lock desconocido".to_owned()),
        Ok(LockProbe::Held) => {
            let ack = folder.join(format!(".backup-paused-{generation}"));
            if fs::read(ack).is_ok() {
                Pause::Confirmed
            } else {
                Pause::Waits
            }
        }
        Err(why) => Pause::Doubtful(format!("{why}; se conserva")),
    }
}

fn authorize(folder: &Path, memory: &Path, generation: &str) -> Result<LockProbe, &'static str> {
    let unreadable = |_| "marker_unreadable";
    let marker = folder.join(format!("{MARKER}{generation}"));
    if !fs::symlink_metadata(&marker).map_err(unreadable)?.is_file() {
        return Err("marker_invalid");
    }
    let real = |path: &Path| hub_js::path::realpath_promises(path);
    let root = real(folder).map_err(unreadable)?;
    if real(&marker).map_err(unreadable)? != root.join(format!("{MARKER}{generation}")) {
        return Err("marker_path_invalid");
    }
    let text = fs::read_to_string(&marker).map_err(unreadable)?;
    let data = hub_js::parse(&text).map_err(|_| "marker_unreadable")?;
    let own = |value: Option<&hub_js::JsValue>| match value {
        Some(hub_js::JsValue::String(text)) => text.to_utf8(),
        _ => None,
    };
    let token = own(data.get("owner").and_then(|owner| owner.get("token")));
    let token = token.filter(|token| !token.is_empty());
    let (Some(token), Ok(memory_root)) = (token, real(memory)) else {
        return Err("marker_fields_invalid");
    };
    if own(data.get("generation")).as_deref() != Some(generation) {
        return Err("marker_fields_invalid");
    }
    let expected = memory
        .join("backups")
        .join(format!(".capture-{generation}.lock"));
    let absent = hub_js::JsValue::Null;
    let field = |name: &str| data.get(name).unwrap_or(&absent);
    let inspected = locks::inspect_pause_lock(&expected, field("lock"), field("lock_identity"));
    let lock = inspected.map_err(|_| "marker_unreadable")??;
    if !lock.identity.path.starts_with(&memory_root) {
        return Err("lock_outside_memory");
    }
    if lock.owner.token != token {
        return Err("lock_owner_mismatch");
    }
    Ok(lock.probe)
}

/// Every copy that asks. The lock that comes with them keeps another from asking meanwhile.
fn read_pauses(
    folder: &Path,
    memory: &Path,
) -> Result<Option<(ExclusiveLock, Vec<Asked>)>, String> {
    if !folder.is_dir() {
        return Ok(None);
    }
    let lock = locks::recordings_lock_path(folder, Some(memory));
    let lock = lock.and_then(|lock| locks::acquire_file_lock(&lock, LockOptions::default()));
    let lock =
        lock.map_err(|error| format!("no se pudo bloquear el directorio de grabaciones: {error}"))?;
    let entries = fs::read_dir(folder)
        .map_err(|error| format!("no se pudieron enumerar las pausas: {error}"))?;
    let mut asked = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(generation) = name.to_str().and_then(|name| name.strip_prefix(MARKER)) else {
            continue;
        };
        if generation.is_empty() {
            continue;
        }
        let pause = read_pause(folder, memory, generation);
        if matches!(pause, Pause::Over) {
            let _ = fs::remove_file(entry.path());
            let _ = fs::remove_file(folder.join(format!(".backup-paused-{generation}")));
            continue;
        }
        asked.push(Asked {
            generation: generation.to_owned(),
            pause,
        });
    }
    Ok(Some((lock, asked)))
}

/// The recordings that already ended. The one of now and the ones that were cut stay out of the copy.
fn ended_recordings(folder: &Path, current: &str) -> std::io::Result<Vec<String>> {
    let mut ended = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !entry.file_type()?.is_dir() || !is_recording_id(&name) || name == current {
            continue;
        }
        let meta = read_json(&entry.path().join(FILE));
        if meta.is_some_and(|meta| has(&meta, "ended_at")) {
            ended.push(name);
        }
    }
    ended.sort();
    Ok(ended)
}

impl Recordings {
    /// Who asks while it looks does not wait: the next look is soon.
    pub(super) async fn look_at_pauses(self) {
        let Ok(_looking) = self.0.looking_at_pauses.try_lock() else {
            return;
        };
        let (folder, memory) = (self.0.parts.folder.clone(), self.0.parts.memory.clone());
        let read = blocking(move || read_pauses(&folder, &memory)).await;
        let (_lock, asked) = match read {
            Some(Ok(Some(read))) => read,
            Some(Err(error)) => return self.tell_once("", &error),
            _ => return,
        };
        let generations: BTreeSet<String> =
            asked.iter().map(|asked| asked.generation.clone()).collect();
        self.0.pauses.send_if_modified(|pauses| {
            let changes = *pauses != generations;
            *pauses = generations;
            changes
        });
        for Asked { generation, pause } in asked {
            match pause {
                Pause::Doubtful(why) => self.tell_once(&generation, &why),
                Pause::Waits => {
                    // What is being given ends first, and nothing else begins.
                    drop(self.0.delivering.lock().await);
                    self.confirm(&generation).await;
                }
                Pause::Over | Pause::Confirmed => {}
            }
        }
    }

    async fn confirm(&self, generation: &str) {
        let (folder, current) = (self.0.parts.folder.clone(), self.state().current.id.clone());
        let (ack, now) = (generation.to_owned(), hub_js::iso_string(self.now()));
        let confirmed = blocking(move || {
            let ended = ended_recordings(&folder, &current)?;
            let told = json!({ "generation": ack, "at": now, "finalized": ended });
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(folder.join(format!(".backup-paused-{ack}")))?;
            file.write_all(told.to_string().as_bytes())
        });
        if let Some(Err(error)) = confirmed.await {
            self.tell_once(generation, &format!("no se pudo confirmar: {error}"));
        }
    }

    /// It is looked at ten times a second, so the same is written once.
    fn tell_once(&self, generation: &str, why: &str) {
        let line = match generation {
            "" => format!("[backup] {why}"),
            _ => format!("[backup] pausa de grabaciones {generation}: {why}"),
        };
        let mut told = crate::lock(&self.0.told);
        if told.as_deref() != Some(&*line) {
            self.log(&line);
            *told = Some(line);
        }
    }
}
