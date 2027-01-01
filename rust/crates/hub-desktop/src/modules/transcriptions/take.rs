//! The recording in course. Each track is written in pieces as they arrive, in
//! order, and `meta.json` tells when each began.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hub_store::locks::{self, LockOptions, SharedLock};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use super::meta::{FILE, Hint, Meta, TrackMeta, Tracks};
use super::{
    Capture, Click, Current, Failure, Guarded, Phase, Recordings, Request, State, Track, blocking,
};
use crate::update::journal::write_json_durable;

const LIMIT: Duration = Duration::from_secs(3 * 60 * 60);
const HINTS: usize = 12_000;
/// The same name is written again after this.
const HINT_EVERY: f64 = 10_000.0;

/// A recording that ended with audio.
pub struct Finished {
    pub folder: PathBuf,
    pub meta: Meta,
}

/// `None` inside while it ends.
pub(super) type End = watch::Receiver<Option<Option<Arc<Finished>>>>;

enum Work {
    Began(Track, f64),
    Failed(Track, String),
    Audio(Track, Vec<u8>),
    Levels(Option<f64>, Option<f64>),
    Name(f64, String),
    Unreadable,
    Readable,
    Save,
    /// Told when everything from before is done.
    Settle(oneshot::Sender<()>),
}

/// What [`Capture`] tells while it records. It never waits.
#[derive(Clone)]
pub struct Ear(mpsc::UnboundedSender<Work>);

impl Ear {
    fn tell(&self, work: Work) {
        // Without anybody who listens the recording ended.
        let _ = self.0.send(work);
    }

    /// When a track opened, in milliseconds.
    pub fn began(&self, track: Track, at: f64) {
        self.tell(Work::Began(track, at));
    }

    pub fn failed(&self, track: Track, message: String) {
        self.tell(Work::Failed(track, message));
    }

    pub fn audio(&self, track: Track, bytes: Vec<u8>) {
        self.tell(Work::Audio(track, bytes));
    }

    /// How loud each track is, from 0 to 1.
    pub fn levels(&self, mic: Option<f64>, system: Option<f64>) {
        self.tell(Work::Levels(mic, system));
    }

    /// Who talks, as the picture of the call shows it.
    pub fn name(&self, at: f64, name: String) {
        self.tell(Work::Name(at, name));
    }

    /// The picture of the call could not be read.
    pub fn unreadable(&self) {
        self.tell(Work::Unreadable);
    }

    /// The others began to talk, so the name of who does it could be read.
    pub fn readable(&self) {
        self.tell(Work::Readable);
    }
}

/// Why a recording ends without the person asking for it.
#[derive(Clone, Copy)]
enum Alone {
    Limit,
    CaptureLost,
    StorageFailed,
}

pub(super) struct Take {
    number: u64,
    pub capture: Arc<dyn Capture>,
    pub meta: Meta,
    folder: PathBuf,
    work: mpsc::UnboundedSender<Work>,
    limit: Option<Guarded>,
    is_storage_broken: bool,
    /// A piece may have been written in part: nothing is added after it.
    unwritten: Vec<Track>,
}

impl Take {
    pub fn save(&self) {
        let _ = self.work.send(Work::Save);
    }
}

/// What a time is in a JSON document of 1.0.3.
fn number(at: f64) -> Value {
    #[allow(clippy::cast_possible_truncation)]
    let whole = at as i64;
    #[allow(clippy::cast_precision_loss)]
    if whole as f64 == at {
        whole.into()
    } else {
        at.into()
    }
}

fn create_folder(folder: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

pub(super) fn write_json(path: &Path, value: &Value) -> io::Result<()> {
    let value = hub_js::parse(&value.to_string());
    let value = value.map_err(|error| io::Error::other(error.to_string()))?;
    write_json_durable(path, &value)
}

fn append(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(bytes)
}

/// Keeps a copy of the data from being taken in the middle of what is recorded or given.
pub(super) fn keep_data_still(folder: &Path, memory: &Path) -> Result<SharedLock, String> {
    create_folder(folder).map_err(|error| error.to_string())?;
    let path = locks::recording_activity_path(folder, memory);
    let lock = path.and_then(|path| locks::acquire_shared_lock(&path, LockOptions::default()));
    lock.map_err(|error| error.to_string())
}

impl Recordings {
    /// Whether it records in the end.
    pub(super) async fn begin(&self, request: Request) -> bool {
        let host = &*self.0.parts.host;
        let may = |state: &State| state.offers.is_enabled() && !host.is_leaving();
        if !may(&self.state()) {
            return false;
        }
        self.refresh().await;
        if !may(&self.state()) {
            return false;
        }
        let (folder, memory) = (self.0.parts.folder.clone(), self.0.parts.memory.clone());
        let lease = blocking(move || keep_data_still(&folder, &memory)).await;
        let Some(Ok(lease)) = lease else {
            return false;
        };
        let event = request.event.as_ref();
        let title = event.map(|event| event.title().to_owned());
        let (number, current) = {
            let mut state = self.state();
            if state.lease.is_some() || state.is_active() || !may(&state) {
                return false;
            }
            state.lease = Some(lease);
            state.generation += 1;
            state.current = Current {
                phase: Phase::Starting,
                id: uuid::Uuid::new_v4().to_string(),
                title: Some(title.filter(|it| !it.is_empty()).unwrap_or(request.title)),
                event_id: event.and_then(|event| event.optional("event_id")),
                started_at: hub_js::iso_string(self.now()),
                scheduled_end: event.and_then(|event| event.optional("end")),
                error: None,
            };
            self.changed(&mut state);
            (state.generation, state.current.clone())
        };
        let meta = Meta {
            schema: 1,
            id: current.id,
            title: current.title.unwrap_or_default(),
            event_id: current.event_id,
            scheduled_end: current.scheduled_end,
            calendar_event: request.event.map(|event| event.to_value()),
            match_calendar_on_save: request.matches,
            started_at: current.started_at.unwrap_or_default(),
            ended_at: None,
            tracks: Tracks::default(),
            speaker_hints: Vec::new(),
            app_version: self.0.parts.version.clone(),
            incomplete: false,
        };
        let failure = match self.open(number, meta).await {
            Ok(is_recording) => return is_recording,
            Err(failure) => failure,
        };
        {
            let mut state = self.state();
            if state.generation != number {
                return false;
            }
            state.current = Current {
                error: Some(failure),
                ..Current::default()
            };
            self.changed(&mut state);
        }
        match failure {
            Failure::MicrophoneDenied => {
                self.tell("recording.micDeniedTitle", "recording.micDeniedBody");
            }
            _ => self.tell("recording.failedTitle", "recording.failedBody"),
        }
        false
    }

    /// `false` when it was given up meanwhile.
    async fn open(&self, number: u64, meta: Meta) -> Result<bool, Failure> {
        let host = &*self.0.parts.host;
        let is_given_up = || self.state().generation != number;
        let allowed = host.microphone_allowed().await;
        if is_given_up() {
            return Ok(false);
        }
        if !allowed {
            return Err(Failure::MicrophoneDenied);
        }
        let failed = |error: String| {
            self.log(&format!("[recording] no pudo iniciar: {error}"));
            Failure::CaptureFailed
        };
        let folder = self.0.parts.folder.join(&meta.id);
        let (into, written) = (folder.clone(), serde_json::to_value(&meta));
        let written = written.map_err(|error| failed(error.to_string()))?;
        let prepared = blocking(move || {
            create_folder(&into)?;
            write_json(&into.join(FILE), &written)
        });
        let prepared = prepared.await;
        if is_given_up() {
            return Ok(false);
        }
        prepared
            .unwrap_or_else(|| Err(io::Error::other("sin respuesta")))
            .map_err(|error| failed(error.to_string()))?;
        let (work, heard) = mpsc::unbounded_channel();
        let capture = match host.capture(Ear(work.clone())).await {
            Ok(capture) => capture,
            Err(_) if is_given_up() => return Ok(false),
            Err(error) => return Err(failed(error)),
        };
        let mut state = self.state();
        if state.generation != number {
            capture.close();
            return Ok(false);
        }
        capture.start();
        let own = Arc::downgrade(&self.0);
        let limit = tokio::spawn(async move {
            tokio::time::sleep(LIMIT).await;
            if let Some(own) = own.upgrade() {
                // Apart: the end of the recording ends this wait.
                tokio::spawn(Self(own).end_alone(Alone::Limit));
            }
        });
        state.take = Some(Take {
            number,
            capture,
            meta,
            folder,
            work,
            limit: Some(Guarded(limit)),
            is_storage_broken: false,
            unwritten: Vec::new(),
        });
        state.current.phase = Phase::Recording;
        self.changed(&mut state);
        drop(state);
        tokio::spawn(self.clone().listen(number, heard));
        Ok(true)
    }

    async fn listen(self, number: u64, mut heard: mpsc::UnboundedReceiver<Work>) {
        while let Some(work) = heard.recv().await {
            match work {
                // Saved before the next work: a track that meta.json lacks is not delivered.
                Work::Began(track, at) => {
                    self.began(number, track, at);
                    self.save(number).await;
                }
                Work::Failed(track, message) => self.failed(number, track, &message),
                Work::Audio(track, bytes) => self.write(number, track, bytes).await,
                Work::Levels(mic, system) => {
                    let now = self.now();
                    self.state().reminders.hear(mic, system, now);
                }
                Work::Name(at, name) => self.named(number, at, name),
                Work::Unreadable => self.tell("tray.recordWindow", "recording.noWindow"),
                Work::Readable => {
                    let state = self.state();
                    let (title, body) = ("recording.visualTitle", "recording.visualHint");
                    let click = Click::Source(state.current.id.clone());
                    self.tell_with(&state, self.say(title), self.say(body), click);
                }
                Work::Save => self.save(number).await,
                Work::Settle(done) => {
                    let _ = done.send(());
                }
            }
        }
    }

    fn began(&self, number: u64, track: Track, at: f64) {
        let mut state = self.state();
        let Some(take) = state.own_take(number) else {
            return;
        };
        #[allow(clippy::cast_possible_truncation)]
        let started_at = hub_js::iso_string(at as i64);
        *take.meta.tracks.slot(track) = Some(TrackMeta {
            file: track.file(),
            started_at,
            ..TrackMeta::default()
        });
        self.log(&format!("[recording] pista {} abierta", track.name()));
    }

    fn failed(&self, number: u64, track: Track, message: &str) {
        let mut state = self.state();
        // The tracks of a recording that is ending also end, and that is not a failure.
        if state.stopping.is_some() {
            return;
        }
        let is_recording = state.current.phase == Phase::Recording;
        let Some(take) = state.own_take(number) else {
            return;
        };
        let units: Vec<u16> = message.encode_utf16().take(300).collect();
        let detail = String::from_utf16_lossy(&units);
        let slot = take.meta.tracks.slot(track);
        let cut = match slot {
            Some(known) if known.is_broken() => return,
            Some(known) if known.started_at.is_some() => {
                known.interrupted = Some(detail);
                "se cortó"
            }
            _ => {
                *slot = Some(TrackMeta {
                    file: track.file(),
                    error: Some(detail),
                    ..TrackMeta::default()
                });
                "no abrió"
            }
        };
        take.save();
        // One that told nothing yet is still expected: at the beginning they come seconds apart.
        let is_expected = |track: Track| {
            let known = take.meta.tracks.of(track);
            known.is_none_or(|known| !known.is_broken())
        };
        let goes_on = Track::ALL.into_iter().any(is_expected);
        self.log(&format!(
            "[recording] pista {} {cut}: {message}",
            track.name()
        ));
        if !is_recording {
            return;
        }
        if goes_on {
            let body = match track {
                Track::Mic => "recording.micLostBody",
                Track::System if cfg!(target_os = "linux") => "recording.linuxSystemLost",
                Track::System => "recording.systemLostBody",
            };
            let title = self.say("recording.trackLostTitle");
            self.tell_with(&state, title, self.say(body), Click::Nothing);
        } else {
            tokio::spawn(self.clone().end_alone(Alone::CaptureLost));
        }
    }

    fn named(&self, number: u64, at: f64, name: String) {
        let mut state = self.state();
        if state.current.phase != Phase::Recording || !at.is_finite() {
            return;
        }
        let Some(take) = state.own_take(number) else {
            return;
        };
        let hints = &mut take.meta.speaker_hints;
        let is_known = hints.last().is_some_and(|last| {
            last.name == name && at - last.at.as_f64().unwrap_or_default() < HINT_EVERY
        });
        if hints.len() < HINTS && !is_known {
            hints.push(Hint {
                at: self::number(at),
                name,
            });
        }
    }

    async fn write(&self, number: u64, track: Track, bytes: Vec<u8>) {
        let path = {
            let mut state = self.state();
            let take = state.own_take(number);
            take.filter(|take| !take.unwritten.contains(&track))
                .and_then(|take| {
                    let known = take.meta.tracks.of(track)?;
                    let takes = known.error.is_none() && !bytes.is_empty();
                    takes.then(|| take.folder.join(&known.file))
                })
        };
        let Some(path) = path else { return };
        let size = bytes.len();
        let written = blocking(move || append(&path, &bytes)).await;
        let error = match written {
            Some(Ok(())) => None,
            Some(Err(error)) => Some(error.to_string()),
            None => Some("sin respuesta".to_owned()),
        };
        {
            let mut state = self.state();
            let Some(take) = state.own_take(number) else {
                return;
            };
            if error.is_some() {
                take.unwritten.push(track);
            }
            if let Some(known) = take.meta.tracks.slot(track) {
                match error {
                    None => known.bytes += size,
                    Some(_) => known.interrupted = Some("audio write failed".to_owned()),
                }
            }
        }
        if let Some(error) = error {
            self.unwritten(number, &error);
        }
    }

    async fn save(&self, number: u64) {
        let kept = {
            let mut state = self.state();
            let take = state.own_take(number);
            take.map(|take| (take.folder.join(FILE), serde_json::to_value(&take.meta)))
        };
        let Some((path, meta)) = kept else { return };
        let written = blocking(move || write_json(&path, &meta?)).await;
        if let Some(Err(error)) = written {
            self.unwritten(number, &error.to_string());
        }
    }

    /// What reached the disk is kept, and the recording ends.
    fn unwritten(&self, number: u64, error: &str) {
        self.log(&format!("[recording] escritura fallida: {error}"));
        let mut state = self.state();
        let is_stopping = state.stopping.is_some();
        let Some(take) = state.own_take(number) else {
            return;
        };
        take.meta.incomplete = true;
        if !std::mem::replace(&mut take.is_storage_broken, true) && !is_stopping {
            tokio::spawn(self.clone().end_alone(Alone::StorageFailed));
        }
    }

    async fn end_alone(self, why: Alone) {
        let finished = self.end().await;
        match why {
            Alone::StorageFailed => {}
            Alone::Limit => self.tell("recording.limitTitle", "recording.limitBody"),
            Alone::CaptureLost if finished.is_some() => {
                self.tell("recording.captureLostTitle", "recording.captureLostBody");
            }
            Alone::CaptureLost => {
                return self.tell("recording.failedTitle", "recording.failedBody");
            }
        }
        self.finished(finished).await;
    }

    /// Gives what was recorded if some track left audio.
    pub(super) async fn end(&self) -> Option<Arc<Finished>> {
        let end = self.ending(&mut self.state());
        ended(end).await
    }

    /// Who asks while it ends waits for the same end.
    pub(super) fn ending(&self, state: &mut State) -> Option<End> {
        if state.stopping.is_some() {
            return state.stopping.clone();
        }
        match state.current.phase {
            Phase::Starting => {
                // What is still opening sees that it was given up and closes there.
                state.generation += 1;
                state.current = Current::default();
                self.changed(state);
                None
            }
            Phase::Recording => {
                let (tell, end) = watch::channel(None);
                state.stopping = Some(end.clone());
                state.current.phase = Phase::Stopping;
                self.changed(state);
                let own = self.clone();
                // Apart: it ends even if nobody waits for it any more.
                tokio::spawn(async move { tell.send(Some(own.close().await)) });
                Some(end)
            }
            _ => None,
        }
    }

    async fn close(&self) -> Option<Arc<Finished>> {
        let (number, capture, settled) = {
            let mut state = self.state();
            let take = state.take.as_mut()?;
            take.limit = None;
            let (done, settled) = oneshot::channel();
            (
                take.number,
                take.capture.clone(),
                (take.work.clone(), done, settled),
            )
        };
        let stopped = capture.stop().await;
        capture.close();
        let (work, done, settled) = settled;
        let _ = work.send(Work::Settle(done));
        let _ = settled.await;
        {
            let mut state = self.state();
            let take = state.own_take(number)?;
            let meta = &mut take.meta;
            meta.ended_at = hub_js::iso_string(self.now());
            meta.incomplete |= stopped.is_err();
            for track in meta.tracks.iter_mut() {
                if track.started_at.is_some() && track.bytes == 0 && !track.is_broken() {
                    track.interrupted = Some("no audio samples received".to_owned());
                }
                meta.incomplete |= track.is_broken();
            }
        }
        if let Err(error) = stopped {
            self.log(&format!(
                "[recording] la ventana de captura no confirmó la parada: {error}"
            ));
        }
        self.save(number).await;
        let mut state = self.state();
        let mut take = state.take.take()?;
        state.stopping = None;
        state.current = Current {
            error: take.is_storage_broken.then_some(Failure::StorageFailed),
            ..Current::default()
        };
        self.changed(&mut state);
        let is_heard = take.meta.tracks.iter_mut().any(|track| track.bytes > 0);
        let (folder, meta) = (take.folder, take.meta);
        is_heard.then(|| Arc::new(Finished { folder, meta }))
    }
}

pub(super) async fn ended(end: Option<End>) -> Option<Arc<Finished>> {
    let mut end = end?;
    let ended = end.wait_for(Option::is_some).await;
    ended.ok().and_then(|ended| ended.clone().flatten())
}

impl State {
    fn own_take(&mut self, number: u64) -> Option<&mut Take> {
        self.take.as_mut().filter(|take| take.number == number)
    }
}
