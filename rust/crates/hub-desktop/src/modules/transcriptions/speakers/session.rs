//! What `recorder-window.ts` does with the names of one recording: the source that was chosen, when
//! a picture of it is taken and read, and what is told of it.

use std::sync::{Arc, Mutex, MutexGuard, Weak};

use hub_memory::cancel::{Cancel, CancelHandle};

use super::reader::{Reader, Unreadable, png};
use super::screens::{Screens, Window, offered};
use super::tab::{OnPicture, Sent, Tab};
use super::view::{Frame, MOST_AGE, MOST_BYTES, Region, View};
use crate::i18n::Texts;
use crate::modules::transcriptions::{Ear, Source};
use crate::{BoxFuture, Clock, lock};

/// The others are talking enough to offer to read who does.
const OFFERED_ABOVE: f64 = 0.003;

/// Reads the name in the file of a picture.
pub trait ReadsNames: Send + Sync {
    fn read<'a>(
        &'a self,
        picture: &'a [u8],
        tile: bool,
        cancel: &'a Cancel,
    ) -> BoxFuture<'a, Result<Option<String>, Unreadable>>;
    fn close(&self) -> BoxFuture<'_, ()>;
}

impl ReadsNames for Reader {
    fn read<'a>(
        &'a self,
        picture: &'a [u8],
        tile: bool,
        cancel: &'a Cancel,
    ) -> BoxFuture<'a, Result<Option<String>, Unreadable>> {
        Box::pin(Self::read(self, picture, tile, cancel))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(Self::close(self))
    }
}

/// Where what is read goes.
pub trait Heard: Send + Sync {
    fn name(&self, at: i64, name: String);
    fn unreadable(&self);
    fn readable(&self);
}

impl Heard for Ear {
    fn name(&self, at: i64, name: String) {
        #[allow(clippy::cast_precision_loss)]
        Self::name(self, at as f64, name);
    }

    fn unreadable(&self) {
        Self::unreadable(self);
    }

    fn readable(&self) {
        Self::readable(self);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// The window, and whether the person marks where the name appears.
    Window { id: u64, marks: bool },
    /// Nothing is read from now on.
    Without,
    /// Everything stays as it was.
    Nothing,
}

/// What is asked of the person.
pub trait Chooser: Send + Sync {
    fn choose(&self, windows: Vec<Window>) -> BoxFuture<'_, Choice>;
    /// The part where the name appears, over the picture; `None` when the person gives up.
    fn mark(&self, picture: Frame) -> BoxFuture<'_, Option<Region>>;
    /// Opens the page of the tab in the browser.
    fn open(&self, url: &str) -> Result<(), String>;
}

pub struct Parts {
    pub screens: Arc<dyn Screens>,
    pub chooser: Arc<dyn Chooser>,
    pub reader: Arc<dyn ReadsNames>,
    pub heard: Arc<dyn Heard>,
    pub texts: Arc<Texts>,
    pub now: Clock,
}

#[derive(Default)]
struct State {
    /// Changes with each source, so that what was asked of another one is dropped.
    selection: u64,
    selected: bool,
    window: Option<u64>,
    tab: Option<Arc<Tab>>,
    view: View,
    failed: bool,
    offered: bool,
    looking: bool,
    reading: bool,
    over: bool,
}

pub struct Names {
    parts: Parts,
    state: Mutex<State>,
    cancel: (CancelHandle, Cancel),
    own: Weak<Names>,
}

impl State {
    /// Leaves the source that was chosen.
    fn reset(&mut self) {
        self.selection += 1;
        self.selected = false;
        self.window = None;
        if let Some(tab) = self.tab.take() {
            tab.close();
        }
        self.view.stop();
    }
}

impl Names {
    #[must_use]
    pub fn new(parts: Parts) -> Arc<Self> {
        Arc::new_cyclic(|own| Self {
            parts,
            state: Mutex::default(),
            cancel: Cancel::pair(),
            own: own.clone(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// How loud the others are, ten times in a second.
    pub fn level(&self, level: f64) {
        let mut state = self.state();
        if state.over {
            return;
        }
        if !state.offered && !state.selected && level > OFFERED_ABOVE {
            state.offered = true;
            self.parts.heard.readable();
        }
        if let Some(tab) = &state.tab {
            tab.sample(level);
            return;
        }
        let (Some(window), Some(own)) = (state.window, self.own.upgrade()) else {
            return;
        };
        let now = (self.parts.now)();
        let ready = !state.looking;
        if state.view.heard(level, now, ready) {
            state.looking = true;
            let selection = state.selection;
            tokio::spawn(async move {
                own.look(selection, window, now).await;
                own.state().looking = false;
            });
        }
    }

    /// Takes a picture of the window and reads what changed in it.
    async fn look(&self, selection: u64, window: u64, at: i64) {
        let picture = self.parts.screens.picture(window).await;
        let sample = {
            let mut state = self.state();
            if state.selection != selection {
                return;
            }
            let Ok(picture) = picture else {
                state.view.stop();
                state.window = None;
                drop(state);
                self.fail(selection);
                return;
            };
            state.view.inspect(&picture, at)
        };
        let Some(sample) = sample else { return };
        match png(&sample) {
            Ok(file) => {
                self.read(selection, at, sample.tile, file).await;
            }
            Err(Unreadable) => self.fail(selection),
        }
    }

    /// Told once for each source.
    fn fail(&self, selection: u64) {
        let mut state = self.state();
        if state.selection == selection && !state.over && !state.failed {
            state.failed = true;
            self.parts.heard.unreadable();
        }
    }

    /// Whether the source is to go on sending pictures.
    async fn read(&self, selection: u64, at: i64, tile: bool, picture: Vec<u8>) -> bool {
        {
            let mut state = self.state();
            if !state.selected || state.over || state.failed || state.selection != selection {
                return false;
            }
            if state.reading {
                return true;
            }
            let age = (self.parts.now)().saturating_sub(at).saturating_abs();
            if picture.len() > MOST_BYTES || age > MOST_AGE {
                return false;
            }
            state.reading = true;
        }
        let read = self.parts.reader.read(&picture, tile, &self.cancel.1).await;
        let mut state = self.state();
        state.reading = false;
        let is_current = state.selection == selection && !state.over;
        match read {
            Ok(name) => {
                if let Some(name) = name.filter(|_| is_current) {
                    self.parts.heard.name(at, name);
                }
                is_current
            }
            Err(Unreadable) => {
                drop(state);
                self.fail(selection);
                false
            }
        }
    }

    /// Offers to choose where the names are read from.
    pub async fn choose(&self, source: Source) -> Result<(), String> {
        match source {
            Source::Window => self.choose_window().await,
            Source::Tab => self.open_tab().await,
        }
    }

    async fn choose_window(&self) -> Result<(), String> {
        let gone = |_| "the system does not give the windows".to_owned();
        let windows = offered(self.parts.screens.windows().await.map_err(gone)?);
        if windows.is_empty() {
            return Err("there is no window".to_owned());
        }
        let own = self.own.upgrade().ok_or("the recording ended")?;
        // The person answers when they want to: nothing waits for it.
        tokio::spawn(async move {
            let choice = own.cancel.1.or(own.parts.chooser.choose(windows)).await;
            own.chosen(choice.unwrap_or(Choice::Nothing)).await;
        });
        Ok(())
    }

    async fn chosen(&self, choice: Choice) {
        let (selection, id, marks) = {
            let mut state = self.state();
            if state.over || choice == Choice::Nothing {
                return;
            }
            state.reset();
            let Choice::Window { id, marks } = choice else {
                return;
            };
            state.selected = true;
            state.failed = false;
            if !marks {
                state.window = Some(id);
            }
            (state.selection, id, marks)
        };
        if !marks {
            return;
        }
        let Ok(picture) = self.parts.screens.picture(id).await else {
            self.fail(selection);
            return;
        };
        if self.state().selection != selection {
            return;
        }
        let region = self.cancel.1.or(self.parts.chooser.mark(picture)).await;
        let region = region.flatten();
        let mut state = self.state();
        if state.selection != selection {
            return;
        }
        match region {
            Some(region) => {
                state.view.mark(region);
                state.window = Some(id);
            }
            None => state.reset(),
        }
    }

    async fn open_tab(&self) -> Result<(), String> {
        let selection = {
            let mut state = self.state();
            state.reset();
            state.selection
        };
        let own = self.own.clone();
        let on_picture: OnPicture = Arc::new(move |sent: Sent| {
            let own = own.upgrade();
            Box::pin(async move {
                match own {
                    Some(own) if (sent.connected)() => {
                        own.read(selection, sent.at, sent.tile, sent.picture).await
                    }
                    _ => false,
                }
            })
        });
        let tab = Tab::open(self.parts.texts.clone(), self.parts.now.clone(), on_picture);
        let tab = Arc::new(tab.await.map_err(|error| error.to_string())?);
        {
            let mut state = self.state();
            if state.selection != selection || state.over {
                tab.close();
                return Ok(());
            }
            state.tab = Some(tab.clone());
            state.selected = true;
            state.failed = false;
        }
        let opened = self.parts.chooser.open(&tab.url);
        if opened.is_err() {
            let mut state = self.state();
            if state.selection == selection {
                state.reset();
            }
        }
        opened
    }

    /// The recording ends: nothing else is taken or told.
    pub fn end(&self) {
        {
            let mut state = self.state();
            state.over = true;
            state.reset();
        }
        self.cancel.0.cancel();
    }

    /// Waits for the reader too, which may be in the middle of a picture.
    pub async fn close(&self) {
        self.end();
        self.parts.reader.close().await;
    }
}
