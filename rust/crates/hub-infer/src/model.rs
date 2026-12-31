//! One downloaded model: its state for the settings, its installation and the process that has it
//! in memory, which starts with the first request and leaves after a while without any.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::JobFailure;
use hub_memory::cancel::{Cancel, CancelHandle};
use hub_memory::data::js;
use tokio::sync::watch;
use tokio::time::timeout;

use crate::download::{Progress, Source, check, fetch, place};
use crate::profile::Profile;
use crate::wire::{Ask, Role, Told};
use crate::worker::{Broken, Program, Worker};

/// The one of the hub, in [`Shared::idle`].
pub const IDLE: Duration = Duration::from_secs(30);
const ANSWER: Duration = Duration::from_secs(180);
const SPEECH: Duration = Duration::from_secs(600);
const INSTALL: Duration = Duration::from_secs(60 * 60);

const CLOSED: &str = "El motor de embeddings está cerrado";
const CANCELLED: &str = "Descarga cancelada. Podés reintentar.";
const LATE: &str = "EmbeddingGemma 2 no respondió a tiempo. Reintentá desde Ajustes.";
const SPEECH_LATE: &str =
    "El modelo de transcripción no respondió a tiempo. Reintentá desde Ajustes.";

type Answer = (Told, Vec<Vec<u8>>);

/// Without a message for whoever asked: the failure is of the model.
pub fn unknown(what: impl Into<String>) -> JobFailure {
    JobFailure {
        diagnostic: Some(what.into()),
        ..JobFailure::default()
    }
}

#[derive(Default)]
struct State {
    /// What stops the download in course.
    installing: Option<CancelHandle>,
    progress: Option<Shown>,
    error: Option<String>,
    loaded: bool,
    requests: usize,
    closed: bool,
}

enum Shown {
    File(Progress),
    Checking,
}

/// Everything models share.
pub struct Shared {
    pub program: Program,
    pub source: Source,
    /// How long a process waits for another request.
    pub idle: Duration,
}

pub struct Model {
    profile: Profile,
    cache: PathBuf,
    marker: PathBuf,
    shared: Arc<Shared>,
    state: Mutex<State>,
    /// Whoever holds it is the only one using the process.
    turn: tokio::sync::Mutex<Option<Worker>>,
    /// Told when an installation ends.
    ended: watch::Sender<()>,
    /// Counts the requests, to know that none came in the meantime.
    used: watch::Sender<u64>,
    own: Weak<Self>,
}

/// Counts a request while it waits or runs.
struct Asking<'a>(&'a Model);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.requests = state.requests.saturating_sub(1);
    }
}

fn left(broken: Broken) -> String {
    match broken {
        Broken::Refused(why) | Broken::Unstarted(why) => why,
        Broken::Left(code) => {
            let code = code.map_or_else(|| "null".to_owned(), |code| code.to_string());
            format!("El motor de embeddings se cerró ({code})")
        }
    }
}

impl Model {
    pub fn new(profile: Profile, memory: &Path, shared: Arc<Shared>) -> Arc<Self> {
        let cache = profile.cache(memory);
        let marker = match profile {
            Profile::Text => "ready.json".to_owned(),
            other => format!("ready-{}.json", other.name()),
        };
        Arc::new_cyclic(|own| Self {
            profile,
            marker: cache.join(marker),
            cache,
            shared,
            state: Mutex::default(),
            turn: tokio::sync::Mutex::default(),
            ended: watch::Sender::new(()),
            used: watch::Sender::new(0),
            own: own.clone(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn installed(&self) -> bool {
        let Ok(marker) = std::fs::read_to_string(&self.marker) else {
            return false;
        };
        let marker: serde_json::Value = serde_json::from_str(&marker).unwrap_or_default();
        let folder = self.profile.folder(&self.cache);
        let is_here = |name: &str| {
            std::fs::metadata(folder.join(name)).is_ok_and(|metadata| metadata.len() > 0)
        };
        marker["revision"] == self.profile.model().revision
            && self
                .shared
                .source
                .files(self.profile)
                .iter()
                .all(|file| is_here(file.name))
    }

    pub fn status(&self) -> JsValue {
        let state = self.state();
        let installed = self.installed();
        let named = match (&state.installing, installed, &state.error) {
            (Some(_), ..) => "downloading",
            (None, true, _) => "ready",
            (None, false, Some(_)) => "error",
            (None, false, None) => "missing",
        };
        let mut fields = vec![
            ("model".into(), js(self.profile.model().id)),
            ("state".into(), js(named)),
            ("loaded".into(), js(state.loaded)),
            ("active_requests".into(), js(state.requests as f64)),
            ("idle_ms".into(), js(self.shared.idle.as_millis() as f64)),
        ];
        match &state.progress {
            None => {}
            Some(Shown::Checking) => {
                fields.push(("file".into(), js("Comprobando el módulo local…")));
            }
            Some(Shown::File(progress)) => {
                let (loaded, total) = (progress.loaded as f64, progress.total as f64);
                // The bytes take the name of whether it is in memory.
                fields[2].1 = js(loaded);
                fields.push(("file".into(), js(progress.file.as_str())));
                fields.push(("total".into(), js(total)));
                fields.push(("percent".into(), js(loaded * 100.0 / total)));
            }
        }
        if let Some(error) = &state.error {
            fields.push(("error".into(), js(error.as_str())));
        }
        JsValue::Object(fields.into_iter().collect())
    }

    /// Starts the download, unless it is here or on its way.
    pub fn install(&self) -> Result<JsValue, ContractError> {
        {
            let mut state = self.state();
            let installed = self.installed();
            if state.closed {
                return Err(ContractError::new(503, CLOSED));
            }
            if state.installing.is_some() || installed {
                drop(state);
                return Ok(self.status());
            }
            let Some(own) = self.own.upgrade() else {
                return Err(ContractError::new(503, CLOSED));
            };
            let (stop, cancel) = Cancel::pair();
            state.installing = Some(stop);
            state.error = None;
            state.progress = None;
            tokio::spawn(async move {
                let installed = match cancel.or(timeout(INSTALL, own.bring())).await {
                    None => Err(CANCELLED.to_owned()),
                    Some(Err(_)) => Err(own.late().to_owned()),
                    Some(Ok(installed)) => installed,
                };
                {
                    let mut state = own.state();
                    state.installing = None;
                    state.error = installed.err();
                }
                own.ended.send_replace(());
            });
        }
        Ok(self.status())
    }

    async fn bring(&self) -> Result<(), String> {
        let mut turn = self.turn.lock().await;
        self.release(turn.take()).await;
        let tell = |progress| self.state().progress = Some(Shown::File(progress));
        fetch(&self.shared.source, self.profile, &self.cache, &tell).await?;
        self.state().progress = Some(Shown::Checking);
        let worker = self.start().await.map_err(left)?;
        worker.end().await;
        let written = |error: std::io::Error| error.to_string();
        let marker = serde_json::json!({ "revision": self.profile.model().revision });
        let mut fresh = self.marker.clone().into_os_string();
        fresh.push(".tmp");
        let fresh = PathBuf::from(fresh);
        let text = marker.to_string();
        tokio::fs::write(&fresh, text).await.map_err(written)?;
        if let Err(error) = place(fresh.clone(), self.marker.clone()).await {
            let _ = tokio::fs::remove_file(&fresh).await;
            return Err(error);
        }
        Ok(())
    }

    /// Waits until a download in course stops.
    pub async fn cancel(&self) -> JsValue {
        let mut ended = self.ended.subscribe();
        loop {
            match &self.state().installing {
                None => break,
                Some(stop) => stop.cancel(),
            }
            if ended.changed().await.is_err() {
                break;
            }
        }
        self.status()
    }

    fn late(&self) -> &'static str {
        match self.profile.is_speech() {
            true => SPEECH_LATE,
            false => LATE,
        }
    }

    fn role(&self) -> Role {
        match self.profile {
            Profile::Text => Role::Text,
            Profile::Vision => Role::Vision,
            Profile::Audio => Role::Audio,
            Profile::Speech | Profile::SpeechSmall => Role::Speech,
        }
    }

    async fn start(&self) -> Result<Worker, Broken> {
        let folder = self.profile.folder(&self.cache);
        Worker::start(&self.shared.program, self.role(), &folder).await
    }

    async fn release(&self, worker: Option<Worker>) {
        self.state().loaded = false;
        if let Some(worker) = worker {
            worker.end().await;
        }
    }

    /// One request after the other. The process of one that does not end is not used again.
    pub async fn ask(
        &self,
        ask: Ask,
        blobs: &[&[u8]],
        cancel: &Cancel,
    ) -> Result<Answer, JobFailure> {
        self.state().requests += 1;
        let _asking = Asking(self);
        // Whoever waits for the turn leaves with the signal, and the rest keep theirs.
        let interrupted = JobFailure::default;
        let mut turn = cancel.or(self.turn.lock()).await.ok_or_else(interrupted)?;
        if self.state().closed {
            return Err(ContractError::new(503, CLOSED).into());
        }
        if !self.installed() {
            let message = "Descargá el módulo local desde Memoria → Fuentes y ajustes";
            return Err(ContractError::new(409, message).into());
        }
        let limit = match self.profile.is_speech() {
            true => SPEECH,
            false => ANSWER,
        };
        // Out of its place, so that dropping this future ends the process too.
        let worker = turn.take().and_then(Worker::alive);
        self.state().loaded = false;
        let work = async {
            let mut worker = match worker {
                Some(worker) => worker,
                None => self.load().await.map_err(|why| (why, None))?,
            };
            self.state().loaded = true;
            match timeout(limit, worker.ask(&ask, blobs)).await {
                Err(_) => Err((self.late().to_owned(), Some(worker))),
                Ok(Err(broken)) => Err((left(broken), Some(worker))),
                Ok(Ok(answer)) => Ok((answer, worker)),
            }
        };
        let done = cancel.or(work).await;
        self.idle_later();
        match done {
            None => {
                self.state().loaded = false;
                Err(interrupted())
            }
            Some(Ok((answer, worker))) => {
                *turn = Some(worker);
                Ok(answer)
            }
            Some(Err((why, worker))) => {
                self.release(worker).await;
                Err(unknown(why))
            }
        }
    }

    /// A model that does not load has to be downloaded again.
    async fn load(&self) -> Result<Worker, String> {
        let loaded = async {
            check(&self.shared.source, self.profile, &self.cache).await?;
            match timeout(ANSWER, self.start()).await {
                Err(_) => Err(self.late().to_owned()),
                Ok(started) => started.map_err(left),
            }
        };
        match loaded.await {
            Ok(worker) => {
                self.state().error = None;
                Ok(worker)
            }
            Err(why) => {
                let _ = tokio::fs::remove_file(&self.marker).await;
                self.state().error = Some(why.clone());
                Err(why)
            }
        }
    }

    fn idle_later(&self) {
        self.used.send_modify(|used| *used += 1);
        let (own, mut used) = (self.own.clone(), self.used.subscribe());
        let idle = self.shared.idle;
        tokio::spawn(async move {
            // Another request keeps its own account.
            if timeout(idle, used.changed()).await.is_ok() {
                return;
            }
            let Some(own) = own.upgrade() else { return };
            if let Ok(mut turn) = own.turn.try_lock() {
                own.release(turn.take()).await;
            }
        });
    }

    /// Frees its memory once whoever is using it ends.
    pub async fn unload(&self) {
        let mut turn = self.turn.lock().await;
        self.release(turn.take()).await;
    }

    pub async fn close(&self) {
        self.state().closed = true;
        self.cancel().await;
        self.unload().await;
    }
}
