//! `recorder-window.ts` and `recorder-page.ts` without a window: records the microphone and what the
//! computer plays, each one in its own track.

mod source;
pub mod track;
mod voice;
mod webm;
mod window;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_desktop::BoxFuture;
use hub_desktop::modules::transcriptions::{Capture, Ear, Source, Track};
use tokio::task::AbortHandle;

pub use self::source::microphone_allowed;
use self::track::{Input, Running, Shared};
pub use self::window::SystemScreens;

const LEVELS_EVERY: Duration = Duration::from_secs(2);
const STOP: Duration = Duration::from_secs(8);

/// What [`Recorder`] tells. It never waits.
pub trait Listener: Send + Sync {
    /// In milliseconds of the clock of the computer.
    fn began(&self, track: Track, at: f64);
    fn failed(&self, track: Track, message: String);
    fn audio(&self, track: Track, bytes: Vec<u8>);
    fn levels(&self, mic: Option<f64>, system: Option<f64>);
}

impl Listener for Ear {
    fn began(&self, track: Track, at: f64) {
        Self::began(self, track, at);
    }

    fn failed(&self, track: Track, message: String) {
        Self::failed(self, track, message);
    }

    fn audio(&self, track: Track, bytes: Vec<u8>) {
        Self::audio(self, track, bytes);
    }

    fn levels(&self, mic: Option<f64>, system: Option<f64>) {
        Self::levels(self, mic, system);
    }
}

pub struct Inputs {
    pub mic: Input,
    pub system: Input,
}

pub struct Recorder {
    listener: Arc<dyn Listener>,
    shared: Arc<Shared>,
    inputs: Mutex<Option<Inputs>>,
    running: Mutex<Vec<Running>>,
    levels: Mutex<Option<AbortHandle>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Recorder {
    /// With the devices of the computer. Nothing opens until it starts.
    pub fn new(ear: Ear) -> Self {
        let inputs = Inputs {
            mic: source::microphone(),
            system: source::system(),
        };
        Self::with(Arc::new(ear), inputs)
    }

    pub fn with(listener: Arc<dyn Listener>, inputs: Inputs) -> Self {
        Self {
            listener,
            shared: Arc::default(),
            inputs: Mutex::new(Some(inputs)),
            running: Mutex::default(),
            levels: Mutex::default(),
        }
    }

    fn cancel(&self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        if let Some(levels) = lock(&self.levels).take() {
            levels.abort();
        }
    }
}

impl Capture for Recorder {
    fn start(&self) {
        let Some(Inputs { mic, system }) = lock(&self.inputs).take() else {
            return;
        };
        let record =
            |track, input| track::record(track, input, self.listener.clone(), self.shared.clone());
        lock(&self.running).extend([record(Track::Mic, mic), record(Track::System, system)]);
        let (listener, shared) = (self.listener.clone(), self.shared.clone());
        let levels = tokio::spawn(async move {
            loop {
                tokio::time::sleep(LEVELS_EVERY).await;
                let [mic, system] = shared.take_levels();
                listener.levels(mic, system);
            }
        });
        *lock(&self.levels) = Some(levels.abort_handle());
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        self.cancel();
        let running = std::mem::take(&mut *lock(&self.running));
        Box::pin(async move {
            let ended = async {
                for track in running {
                    if track.opened.load(Ordering::SeqCst) {
                        let _ = track.ended.await;
                    }
                }
            };
            let ended = tokio::time::timeout(STOP, ended).await;
            ended.map_err(|_| "timeout".to_owned())
        })
    }

    fn close(&self) {
        self.cancel();
    }

    fn read_names(&self, _: Source) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("the names are not read yet".to_owned()) })
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.cancel();
    }
}
