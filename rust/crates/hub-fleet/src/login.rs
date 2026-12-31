//! The session of Claude Code of whoever uses the hub: when it expires, who stopped because of it
//! and the way to begin another. What the program writes can have addresses that authorize and data
//! of the account: it is not kept anywhere, and only whether there is a session is read.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use uuid::Uuid;

use crate::launch::{Environment, Launched, Launcher, Order};
use crate::moment;
use crate::programs::environment;
use crate::session::Later;

const PROGRAM: &str = "claude";
const LONGEST_ANSWER: usize = 65_536;
const BETWEEN_LOOKS: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    Ok,
    Required,
    WaitingBrowser,
    Cancelled,
    Expired,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Stopped {
    pub member_id: String,
    pub team_id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct View {
    pub state: LoginState,
    /// Of one time that it expired: who tells it does so once for each.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    pub agents: Vec<Stopped>,
    /// The memory reads its sources with the same session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assistant: Option<bool>,
}

/// Who can stop because of it. That one goes on says nothing of the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Agents,
    Processing,
    Assistant,
}

/// For the leader of a team.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// The same for the same news.
    pub key: String,
    pub restored: bool,
    pub team: String,
    pub observed_at: String,
    pub members: Vec<String>,
}

pub trait Listener: Send + Sync {
    fn enabled(&self) -> bool;
    fn changed(&self);
    fn notify(&self, notice: Notice) -> Later<'_, ()>;
    /// There is a session again.
    fn restored(&self) -> Later<'_, ()>;
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub login: Duration,
    pub look: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            login: Duration::from_secs(10 * 60),
            look: Duration::from_secs(15),
        }
    }
}

#[derive(Clone)]
struct Episode {
    id: String,
    since: String,
    state: LoginState,
    agents: Vec<Stopped>,
    processing: bool,
    assistant: bool,
    /// How many times the agents went on in it: if they stop again it is news again.
    round: u32,
    /// Whether the program agrees that there is no session. If it said that there was one when it
    /// failed, only a new session closes the episode.
    agrees: watch::Receiver<Option<bool>>,
}

struct Browsing {
    id: Uuid,
    /// Why to end it.
    cancel: mpsc::Sender<LoginState>,
    code: mpsc::UnboundedSender<String>,
}

#[derive(Default)]
struct State {
    episode: Option<Episode>,
    browsing: Option<Browsing>,
    looked: Option<Instant>,
}

struct Inner {
    launcher: Launcher,
    environment: Environment,
    folder: PathBuf,
    limits: Limits,
    listener: Arc<dyn Listener>,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct Login(Arc<Inner>);

async fn ignored(mut from: impl AsyncRead + Unpin) {
    let mut piece = [0_u8; 4096];
    while let Ok(1..) = from.read(&mut piece).await {}
}

impl Login {
    pub fn new(
        launcher: Launcher,
        given: Environment,
        folder: PathBuf,
        limits: Limits,
        listener: Arc<dyn Listener>,
    ) -> Self {
        Self(Arc::new(Inner {
            launcher,
            environment: environment(given),
            folder,
            limits,
            listener,
            state: Mutex::default(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self) {
        self.0.listener.changed();
    }

    pub fn view(&self) -> View {
        let state = self.state();
        let Some(episode) = &state.episode else {
            return View {
                state: LoginState::Ok,
                episode: None,
                since: None,
                agents: Vec::new(),
                processing: None,
                assistant: None,
            };
        };
        View {
            state: episode.state,
            episode: Some(episode.id.clone()),
            since: Some(episode.since.clone()),
            agents: episode.agents.clone(),
            processing: Some(episode.processing),
            assistant: Some(episode.assistant),
        }
    }

    /// Notes in the episode, which begins if there is none, who stopped.
    fn stopped(&self, note: impl FnOnce(&mut Episode)) -> Option<Episode> {
        if !self.0.listener.enabled() {
            return None;
        }
        let mut state = self.state();
        let episode = state.episode.get_or_insert_with(|| {
            let (told, agrees) = watch::channel(None);
            let login = self.clone();
            tokio::spawn(async move {
                let _ = told.send(Some(login.is_in().await == Some(false)));
            });
            Episode {
                id: Uuid::new_v4().to_string(),
                since: moment::now(),
                state: LoginState::Required,
                agents: Vec::new(),
                processing: false,
                assistant: false,
                round: 0,
                agrees,
            }
        });
        note(episode);
        Some(episode.clone())
    }

    pub async fn required_by(&self, agent: Stopped) {
        let team = agent.team_id.clone();
        let noted = self.stopped(|episode| {
            let same = |known: &&mut Stopped| known.member_id == agent.member_id;
            match episode.agents.iter_mut().find(same) {
                Some(known) => *known = agent,
                None => episode.agents.push(agent),
            }
        });
        if let Some(episode) = noted {
            self.changed();
            self.tell(&episode, false, &team).await;
        }
    }

    pub fn required_by_processing(&self) {
        if self.stopped(|episode| episode.processing = true).is_some() {
            self.changed();
        }
    }

    pub fn required_by_assistant(&self) {
        if self.stopped(|episode| episode.assistant = true).is_some() {
            self.changed();
        }
    }

    /// One of them has just worked: it no longer waits, and the episode ends with the last one.
    pub async fn works(&self, source: Source) {
        let before = {
            let mut state = self.state();
            if state.browsing.is_some() {
                return;
            }
            let Some(episode) = &mut state.episode else {
                return;
            };
            let waits = match source {
                Source::Agents => !episode.agents.is_empty(),
                Source::Processing => episode.processing,
                Source::Assistant => episode.assistant,
            };
            if !waits {
                return;
            }
            let before = episode.clone();
            match source {
                Source::Agents => {
                    episode.agents.clear();
                    episode.round += 1;
                }
                Source::Processing => episode.processing = false,
                Source::Assistant => episode.assistant = false,
            }
            if episode.agents.is_empty() && !episode.processing && !episode.assistant {
                state.episode = None;
            }
            before
        };
        self.changed();
        match source {
            Source::Processing => self.0.listener.restored().await,
            Source::Agents => self.tell_restored(&before).await,
            Source::Assistant => (),
        }
    }

    /// Whether somebody began a session outside of the hub. Only when it is asked for.
    pub async fn refresh(&self) {
        let episode = {
            let mut state = self.state();
            let recent = |at: Instant| at.elapsed() < BETWEEN_LOOKS;
            let waits = state.browsing.is_none() && !state.looked.is_some_and(recent);
            let Some(episode) = state.episode.clone().filter(|_| waits) else {
                return;
            };
            state.looked = Some(Instant::now());
            episode
        };
        if agrees(&episode).await
            && self.is_in().await == Some(true)
            && self.state().browsing.is_none()
        {
            self.close(&episode).await;
        }
    }

    /// Begins another session, for which the program opens the browser. If one is already on its
    /// way, that one goes on.
    pub fn start(&self) -> View {
        self.browse();
        self.view()
    }

    fn browse(&self) {
        let mut state = self.state();
        let Some(episode) = state.episode.clone() else {
            return;
        };
        if state.browsing.is_some() || !self.0.listener.enabled() {
            return;
        }
        let Some(launched) = self.launch(&["auth", "login"]) else {
            drop(state);
            self.settle(&episode, LoginState::Failed);
            return;
        };
        let id = Uuid::new_v4();
        let (cancel, cancelled) = mpsc::channel(1);
        let (code, codes) = mpsc::unbounded_channel();
        state.browsing = Some(Browsing { id, cancel, code });
        drop(state);
        self.settle(&episode, LoginState::WaitingBrowser);
        let login = self.clone();
        tokio::spawn(async move {
            login
                .browsed(&episode, id, launched, cancelled, codes)
                .await;
        });
    }

    async fn browsed(
        &self,
        episode: &Episode,
        id: Uuid,
        launched: Launched,
        mut cancelled: mpsc::Receiver<LoginState>,
        codes: mpsc::UnboundedReceiver<String>,
    ) {
        let readers = [
            tokio::spawn(ignored(launched.output)),
            tokio::spawn(ignored(launched.errors)),
            tokio::spawn(typed(launched.input, codes)),
        ];
        let limit = tokio::time::sleep(self.0.limits.login);
        tokio::pin!(limit);
        let mut exit = launched.exit;
        let mut outcome = None;
        let exit = loop {
            tokio::select! {
                exit = &mut exit => break exit.unwrap_or_default(),
                why = cancelled.recv(), if outcome.is_none() => {
                    outcome = Some(why.unwrap_or(LoginState::Cancelled));
                    launched.reins.order(Order::Leave).await;
                }
                () = &mut limit, if outcome.is_none() => {
                    outcome = Some(LoginState::Expired);
                    launched.reins.order(Order::Leave).await;
                }
            }
        };
        for reader in readers {
            reader.abort();
        }
        let ours = |state: &State| state.browsing.as_ref().is_some_and(|it| it.id == id);
        if !ours(&self.state()) {
            return;
        }
        // It may have ended well just before it was cancelled. A program that was made to leave
        // tells nothing of that: then it only counts if it had said that there was no session.
        let ended_well = exit.code == Some(0) || agrees(episode).await;
        let is_in = ended_well && self.is_in().await == Some(true);
        {
            let mut state = self.state();
            if !ours(&state) {
                return;
            }
            state.browsing = None;
        }
        if is_in {
            self.close(episode).await;
        } else {
            self.settle(episode, outcome.unwrap_or(LoginState::Failed));
        }
    }

    pub fn cancel(&self) -> View {
        if let Some(browsing) = &self.state().browsing {
            let _ = browsing.cancel.try_send(LoginState::Cancelled);
        }
        self.view()
    }

    /// Gives the program the code that the browser shows. False when nothing waits for one.
    pub fn code(&self, code: &str) -> bool {
        let state = self.state();
        let browsing = state.browsing.as_ref();
        browsing.is_some_and(|browsing| browsing.code.send(format!("{code}\n")).is_ok())
    }

    /// Forgets it, and ends what was on its way: the agents are off or the hub closes.
    pub fn suspend(&self) {
        // Without anybody to cancel it, it is cancelled.
        let mut state = self.state();
        state.browsing = None;
        state.episode = None;
    }

    fn settle(&self, episode: &Episode, to: LoginState) {
        {
            let mut state = self.state();
            match &mut state.episode {
                Some(current) if current.id == episode.id => current.state = to,
                _ => return,
            }
        }
        self.changed();
    }

    async fn close(&self, episode: &Episode) {
        let closed = {
            let mut state = self.state();
            let same = |current: &mut Episode| current.id == episode.id;
            state.episode.take_if(same)
        };
        let Some(closed) = closed else {
            return;
        };
        self.changed();
        self.0.listener.restored().await;
        self.tell_restored(&closed).await;
    }

    async fn tell_restored(&self, episode: &Episode) {
        let mut told: Vec<&str> = Vec::new();
        for agent in &episode.agents {
            if !told.contains(&agent.team_id.as_str()) {
                told.push(&agent.team_id);
                self.tell(episode, true, &agent.team_id).await;
            }
        }
    }

    async fn tell(&self, episode: &Episode, restored: bool, team: &str) {
        let what = match restored {
            true => "restored",
            false => "required",
        };
        let own = episode.agents.iter().filter(|agent| agent.team_id == team);
        let notice = Notice {
            key: format!(
                "claude_session:{}:{}:{team}:{what}",
                episode.id, episode.round
            ),
            restored,
            team: team.to_owned(),
            observed_at: moment::now(),
            members: own.map(|agent| agent.name.clone()).collect(),
        };
        self.0.listener.notify(notice).await;
    }

    fn launch(&self, arguments: &[&str]) -> Option<Launched> {
        let arguments: Vec<String> = arguments.iter().map(|word| (*word).to_owned()).collect();
        let inner = &self.0;
        let launched =
            inner
                .launcher
                .launch(PROGRAM, &arguments, &inner.folder, &inner.environment);
        launched.ok()
    }

    /// `None` when the program does not say it.
    async fn is_in(&self) -> Option<bool> {
        let launched = self.launch(&["auth", "status", "--json"])?;
        drop(launched.input);
        tokio::spawn(ignored(launched.errors));
        let mut output = launched.output.take(LONGEST_ANSWER as u64);
        let mut told = Vec::new();
        let heard = async {
            let _ = output.read_to_end(&mut told).await;
            ignored(output.into_inner()).await;
            let _ = launched.exit.await;
        };
        if timeout(self.0.limits.look, heard).await.is_err() {
            launched.reins.order(Order::End).await;
        }
        let told = hub_js::parse(&String::from_utf8_lossy(&told)).ok()?;
        told.to_serde()["loggedIn"].as_bool()
    }
}

async fn agrees(episode: &Episode) -> bool {
    let mut agrees = episode.agrees.clone();
    let told = agrees.wait_for(Option::is_some).await;
    told.is_ok_and(|told| *told == Some(true))
}

async fn typed(mut input: ChildStdin, mut codes: mpsc::UnboundedReceiver<String>) {
    while let Some(code) = codes.recv().await {
        if input.write_all(code.as_bytes()).await.is_err() || input.flush().await.is_err() {
            return;
        }
    }
    // Closed input is an answer for some programs: it stays open until it ends.
    std::future::pending::<()>().await;
}
