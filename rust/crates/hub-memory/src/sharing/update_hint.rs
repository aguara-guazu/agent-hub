//! `sharing/update-hint.ts`: peer update hints ride the shared event log as `receipt` payloads whose
//! `message` is outside the id space of real messages, so hubs that predate them store them without
//! effect. A hint carries no version, URL or digest: who receives it only checks the official feed.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::schema::{Schema, number, object, record, string};
use hub_js::{JsValue, iso_string};
use serde_json::Value;
use tokio::sync::{Mutex, watch};

use crate::cancel::Cancel;
use crate::data::{js, object as value};
use crate::error::{Error, Result};
use crate::sharing::publications::in_transaction;
use crate::sql::{count, exists, one, text, texts};
use crate::store::Store;

pub(crate) const PREFIX: &str = "agenthub:update-hint:v1:";
const SETTING: &str = "update_hint";
const PER_AUTHOR_MS: i64 = 600_000;
const GLOBAL_MS: i64 = 60_000;
pub(crate) const MAX_WAIT_MS: i64 = 25_000;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Canonical `MAJOR.MINOR.PATCH` of safe integers, as the updater accepts.
fn parts(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.');
    let mut read = || {
        let part = parts.next()?;
        let plain = !part.is_empty()
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'));
        let number = part.parse::<u64>().ok()?;
        (plain && number <= MAX_SAFE_INTEGER).then_some(number)
    };
    let found = [read()?, read()?, read()?];
    parts.next().is_none().then_some(found)
}

fn semver(value: &Value) -> std::result::Result<bool, &'static str> {
    Ok(value.as_str().and_then(parts).is_some())
}

pub(crate) fn version() -> Schema {
    string().refine(semver)
}

fn instant() -> Schema {
    number().int().min(0)
}

static STATE: LazyLock<Schema> = LazyLock::new(|| {
    let pending = object(vec![
        ("version", version()),
        ("nonce", string().regex("^[0-9a-f]{32}$")),
    ])
    .strict();
    object(vec![
        ("generation", instant()),
        ("received_at", string().nullable()),
        ("global_at", instant()),
        ("authors", record(instant())),
        ("announced", record(version())),
        ("last_version", version().nullable()),
        ("outbox", record(pending).default(serde_json::json!({}))),
        ("seen_seq", instant()),
    ])
    .strict()
});

fn well_formed(message: &str) -> bool {
    message.strip_prefix(PREFIX).is_some_and(|nonce| {
        nonce.len() == 32
            && nonce
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// Sets a key as an assignment to a JavaScript object does.
fn set<T>(entries: &mut Vec<(String, T)>, key: &str, value: T) {
    match entries.iter_mut().find(|(known, _)| known == key) {
        Some(entry) => entry.1 = value,
        None => entries.push((key.to_owned(), value)),
    }
}

fn get<'a, T>(entries: &'a [(String, T)], key: &str) -> Option<&'a T> {
    let found = entries.iter().find(|(known, _)| known == key);
    found.map(|(_, value)| value)
}

#[derive(Clone, Default)]
struct State {
    generation: i64,
    received_at: Option<String>,
    global_at: i64,
    authors: Vec<(String, i64)>,
    announced: Vec<(String, String)>,
    /// Highest version this hub announced; a lower one is never announced again.
    last_version: Option<String>,
    /// Hints being published. The nonce is stored before appending, so that after a crash the same
    /// receipt is looked up instead of publishing a second one.
    outbox: Vec<(String, (String, String))>,
    /// Hint receipts up to this sequence were evaluated; those above are replayed after a crash.
    seen_seq: i64,
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn owned(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn integer(value: &Value) -> i64 {
    #[allow(clippy::cast_possible_truncation)]
    let number = value.as_f64().unwrap_or_default() as i64;
    number
}

#[allow(clippy::cast_precision_loss)]
fn numeric(value: i64) -> JsValue {
    JsValue::Number(value as f64)
}

impl State {
    fn parse(stored: &Value) -> Result<Self> {
        let parsed = STATE.parse(Some(stored)).map_err(ContractError::from)?;
        Ok(Self {
            generation: integer(&parsed["generation"]),
            received_at: parsed["received_at"].as_str().map(str::to_owned),
            global_at: integer(&parsed["global_at"]),
            authors: entries(&parsed["authors"])
                .map(|(author, at)| (author.clone(), integer(at)))
                .collect(),
            announced: entries(&parsed["announced"])
                .map(|(project, version)| (project.clone(), owned(version)))
                .collect(),
            last_version: parsed["last_version"].as_str().map(str::to_owned),
            outbox: entries(&parsed["outbox"])
                .map(|(project, pending)| {
                    let pending = (owned(&pending["version"]), owned(&pending["nonce"]));
                    (project.clone(), pending)
                })
                .collect(),
            seen_seq: integer(&parsed["seen_seq"]),
        })
    }

    fn json(&self) -> JsValue {
        fn map<T>(entries: &[(String, T)], value: impl Fn(&T) -> JsValue) -> JsValue {
            let entry = |(key, item): &(String, T)| (key.as_str().into(), value(item));
            JsValue::Object(entries.iter().map(entry).collect())
        }
        let optional = |text: &Option<String>| text.as_deref().map_or(JsValue::Null, js);
        value([
            ("generation", numeric(self.generation)),
            ("received_at", optional(&self.received_at)),
            ("global_at", numeric(self.global_at)),
            ("authors", map(&self.authors, |at| numeric(*at))),
            (
                "announced",
                map(&self.announced, |version| js(version.as_str())),
            ),
            ("last_version", optional(&self.last_version)),
            (
                "outbox",
                map(&self.outbox, |(version, nonce)| {
                    value([
                        ("version", js(version.as_str())),
                        ("nonce", js(nonce.as_str())),
                    ])
                }),
            ),
            ("seen_seq", numeric(self.seen_seq)),
        ])
    }
}

/// How many projects took the hint of a version, and how many could not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Announced {
    pub announced: u64,
    pub skipped: u64,
}

struct Inner {
    store: Store,
    /// Serializes each read, change and write of the state, so that two receipts cannot both pass
    /// a limit.
    turn: Mutex<()>,
    accepted: watch::Sender<u64>,
}

/// Cloning it gives another handle to the same state.
#[derive(Clone)]
pub struct UpdateHints {
    inner: Arc<Inner>,
}

impl UpdateHints {
    pub fn new(store: Store) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                turn: Mutex::new(()),
                accepted: watch::Sender::new(0),
            }),
        }
    }

    fn log(&self, line: &str) {
        self.inner.store.context.signals.log(line);
    }

    fn now(&self) -> i64 {
        self.inner.store.context.clock.now_ms()
    }

    async fn read(&self) -> Result<State> {
        let stored = self
            .inner
            .store
            .read(|sql| {
                let query = "SELECT value FROM settings WHERE key=$1";
                let row = one(sql, query, &[SETTING.into()])?;
                Ok(row
                    .map(|row| row.json("value").map(|value| value.cloned()))
                    .transpose()?
                    .flatten())
            })
            .await?;
        // Without a row the stored hints are replayed: at worst one extra check of the feed. A
        // corrupt one must not reopen the limits, so it fails.
        match stored {
            Some(stored) => State::parse(&stored.to_serde()),
            None => Ok(State::default()),
        }
    }

    async fn write(&self, state: &State) -> Result<()> {
        let stored = state.json();
        crate::sql::write(&self.inner.store.context.db, move |sql| {
            sql.query(
                "INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET \
                 value=excluded.value",
                &[SETTING.into(), hub_store::Param::Json(stored)],
            )?;
            Ok(())
        })
        .await
    }

    async fn own(&self) -> Result<String> {
        in_transaction(&self.inner.store, |book| {
            Ok(book.identity()?.public().id.clone())
        })
        .await
    }

    /// Evaluates every hint stored after the last one evaluated, in log order. To be called after
    /// each stored hint and once at the start, so a crash in between only delays it.
    pub async fn sweep(&self) -> Result<()> {
        let _turn = self.inner.turn.lock().await;
        let mut state = self.read().await?;
        // The head is read first: a receipt stored after it gets a larger sequence and is left for
        // the next sweep.
        let head = self
            .inner
            .store
            .read(|sql| {
                let query = "SELECT COALESCE(max(seq),0) AS seq FROM shared_events";
                Ok(count(one(sql, query, &[])?.as_ref(), "seq"))
            })
            .await?;
        #[allow(clippy::cast_possible_truncation)]
        let head = head as i64;
        if head <= state.seen_seq {
            return Ok(());
        }
        let after = state.seen_seq;
        let rows = self
            .inner
            .store
            .read(move |sql| {
                let rows = sql.query(
                    "SELECT seq, payload->>'message' AS message, document->>'author' AS author
        FROM shared_events WHERE seq>$1 AND seq<=$2 AND payload->>'kind'='receipt' AND payload->>'message' LIKE 'agenthub:update-hint:%' ORDER BY seq",
                    &[
                        hub_store::Param::Integer(after),
                        hub_store::Param::Integer(head),
                    ],
                )?;
                Ok(rows
                    .iter()
                    .map(|row| (text(row, "message"), text(row, "author")))
                    .collect::<Vec<_>>())
            })
            .await?;
        state.seen_seq = head;
        if rows.is_empty() {
            return self.write(&state).await;
        }
        let (own, now) = (self.own().await?, self.now());
        let mut accepted = false;
        for (message, author) in rows {
            if author == own {
                continue;
            }
            let short = author.get(..12).unwrap_or(&author);
            if !well_formed(&message) {
                self.log(&format!(
                    "[updater] pista P2P descartada: formato inválido (autor {short})"
                ));
                continue;
            }
            let last = get(&state.authors, &author).copied().unwrap_or_default();
            if now - last < PER_AUTHOR_MS {
                self.log(&format!("[updater] pista P2P limitada: autor {short}"));
                continue;
            }
            if now - state.global_at < GLOBAL_MS {
                self.log("[updater] pista P2P limitada: límite global");
                continue;
            }
            state.authors.retain(|(_, at)| now - at < PER_AUTHOR_MS);
            set(&mut state.authors, &author, now);
            state.generation += 1;
            state.received_at = iso_string(now);
            state.global_at = now;
            accepted = true;
            self.log(&format!(
                "[updater] pista P2P recibida de {short}; se consultan los releases oficiales"
            ));
        }
        self.write(&state).await?;
        if accepted {
            self.inner.accepted.send_modify(|count| *count += 1);
        }
        Ok(())
    }

    /// Hears the `message` of each received receipt and sweeps for the hints.
    pub fn observe(&self, message: &str) {
        if !message.starts_with(PREFIX) {
            return;
        }
        let hints = self.clone();
        tokio::spawn(async move {
            if let Err(error) = hints.sweep().await {
                hints.log(&format!("[updater] pista P2P no evaluada: {error}"));
            }
        });
    }

    pub async fn generation(&self) -> Result<i64> {
        Ok(self.read().await?.generation)
    }

    /// The generation once it is greater than `after`, or `None` when `wait_ms` elapses or the
    /// request is cancelled.
    pub async fn wait(&self, after: i64, wait_ms: i64, cancel: &Cancel) -> Result<Option<i64>> {
        let deadline = self.now().saturating_add(wait_ms.clamp(0, MAX_WAIT_MS));
        loop {
            // Subscribed before reading, so that a hint accepted in between is not missed.
            let mut accepted = self.inner.accepted.subscribe();
            let generation = self.generation().await?;
            if generation > after {
                return Ok(Some(generation));
            }
            let left = deadline - self.now();
            if left <= 0 || cancel.is_cancelled() {
                return Ok(None);
            }
            let left = Duration::from_millis(left.unsigned_abs());
            tokio::select! {
                _ = accepted.changed() => {}
                () = tokio::time::sleep(left) => {}
                () = cancel.cancelled() => {}
            }
        }
    }

    /// Publishes one hint in each shared project for `version`. A project without access is
    /// skipped and tried again on the next announcement. A version lower than the highest ever
    /// announced is refused. The caller then offers the projects to the peers.
    pub async fn announce(&self, version: &str) -> Result<Announced> {
        check(parts(version).is_some(), "Versión inválida", 422)?;
        let _turn = self.inner.turn.lock().await;
        let mut state = self.read().await?;
        let higher = state
            .last_version
            .as_deref()
            .is_none_or(|last| parts(version) >= parts(last));
        let message = "No se anuncia una versión menor que la ya anunciada";
        check(higher, message, 409)?;
        state.last_version = Some(version.to_owned());
        self.write(&state).await?;
        let own = self.own().await?;
        let projects = self
            .inner
            .store
            .read(|sql| {
                let rows = sql.query("SELECT id FROM shared_projects WHERE enabled=1", &[])?;
                Ok(texts(&rows, "id"))
            })
            .await?;
        let mut done = Announced {
            announced: 0,
            skipped: 0,
        };
        for id in projects {
            if get(&state.announced, &id).is_some_and(|announced| announced == version) {
                continue;
            }
            let kept = get(&state.outbox, &id).filter(|(pending, _)| pending == version);
            let nonce = match kept {
                Some((_, nonce)) => nonce.clone(),
                None => {
                    let nonce = nonce()?;
                    let pending = (version.to_owned(), nonce.clone());
                    set(&mut state.outbox, &id, pending);
                    self.write(&state).await?;
                    nonce
                }
            };
            let message = format!("{PREFIX}{nonce}");
            match self.publish(&id, &own, message).await {
                Ok(()) => {
                    // Counted either way: a receipt recovered after a crash was never offered.
                    done.announced += 1;
                    state.outbox.retain(|(project, _)| *project != id);
                    set(&mut state.announced, &id, version.to_owned());
                    self.write(&state).await?;
                }
                Err(error) => {
                    done.skipped += 1;
                    self.log(&format!(
                        "[updater] pista P2P no publicada en {id}: {error}"
                    ));
                }
            }
        }
        if done.announced > 0 {
            let announced = done.announced;
            self.log(&format!(
                "[updater] pista P2P publicada en {announced} proyecto(s) para {version}"
            ));
        }
        Ok(done)
    }

    async fn publish(&self, project: &str, own: &str, message: String) -> Result<()> {
        let (project, own) = (project.to_owned(), own.to_owned());
        in_transaction(&self.inner.store, move |book| {
            let published = exists(
                book.sql,
                "SELECT id FROM shared_events WHERE project_id=$1 AND payload->>'key' IS NULL \
                 AND payload->>'kind'='receipt' \
                 AND payload->>'message'=$2 AND document->>'author'=$3 LIMIT 1",
                &[
                    project.as_str().into(),
                    message.as_str().into(),
                    own.as_str().into(),
                ],
            )?;
            if published {
                return Ok(());
            }
            let receipt = value([
                ("kind", js("receipt")),
                ("message", js(message)),
                ("state", js("read")),
                ("agent", JsValue::Null),
            ]);
            book.append(&project, &receipt).map(|_| ())
        })
        .await
    }
}

fn nonce() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| Error::Store(hub_store::Error::rejected("random_unavailable")))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
