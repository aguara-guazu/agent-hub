//! One worker: its process, what has been asked of it and what it said last. Everything that
//! changes does so under its lock, which is never held while something is awaited.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hub_js::parse;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use tokio::time::timeout;

use crate::activity::{Kind, Record};
use crate::fleet::{KiroInfo, Observer, Shared};
use crate::launch::{Exit, Launched, Order, Reins};
use crate::moment;
use crate::programs::kind_of_failure;
use crate::questions::Pending as Question;
use crate::status::{Cause, Cli, Ended, Fault, State, Status};

const LONGEST_PACKET: usize = 8_388_608;
const MOST_TURNS: usize = 256;
/// What the last lines have to arrive once the process is gone.
const LAST_WORDS: Duration = Duration::from_millis(500);

pub type Later<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub(crate) type Heard = Result<Value, Fault>;

/// What an answer settles besides whoever waits for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Settles {
    Nothing,
    /// The turn that Codex begins.
    Turn,
    /// The turn of Kiro, which lasts until its answer.
    Prompt(String),
}

struct Waiting {
    settles: Settles,
    answer: oneshot::Sender<Heard>,
}

struct Line {
    text: String,
    written: Option<oneshot::Sender<bool>>,
}

enum Told {
    Status(Box<Status>),
    Mark(oneshot::Sender<()>),
}

/// What only some program needs.
#[derive(Default)]
pub(crate) struct Particular {
    /// The conversation that Claude was given.
    pub conversation: Option<String>,
    pub message: Option<String>,
    pub login_required: bool,
    /// Kiro leaves the permission of its tools to its client.
    pub trusts: bool,
    pub segment: u64,
    pub told: u64,
    /// What Kiro offers for each conversation, while one starts.
    pub offered: Option<HashMap<String, Value>>,
}

pub(crate) struct Live {
    pub status: Status,
    pub record: Record,
    pub questions: Vec<Question>,
    pub own: Particular,
    /// Codex has not said yet which turn it begins.
    pub submitting: bool,
    pub ready: Option<oneshot::Sender<Result<(), Fault>>>,
    pub exited: bool,
    /// Another process took its place.
    pub replaced: bool,
    stopping: bool,
    must_end: bool,
    seq: u64,
    waiting: HashMap<u64, Waiting>,
    completed: VecDeque<String>,
    input: Option<mpsc::UnboundedSender<Line>>,
    streams: Vec<AbortHandle>,
    cleanup: Option<watch::Receiver<bool>>,
    events: mpsc::UnboundedSender<Told>,
    observer: Arc<dyn Observer>,
}

pub(crate) struct Session {
    pub shared: Arc<Shared>,
    live: Mutex<Live>,
    reins: Option<Reins>,
    /// The process is gone, although what it said last may be on its way.
    left: watch::Receiver<bool>,
    closed: watch::Receiver<bool>,
}

impl Live {
    pub fn is_live(&self) -> bool {
        !self.replaced && !self.exited && !self.stopping && !self.status.state.ended()
    }

    /// It failed or was told to leave.
    pub fn is_ending(&self) -> bool {
        self.stopping
    }

    pub fn publish(&mut self, state: State, code: Option<Fault>, cause: Option<Cause>) {
        if matches!(state, State::Idle | State::Failed | State::Stopped) {
            self.record.settle();
        }
        let known = &mut self.status.known;
        let code = code.map(|code| code.0);
        known.first_error = known.first_error.or(code);
        if self.replaced {
            return;
        }
        known.error_code = code;
        known.error_cause = cause.filter(|_| code.is_some());
        known.error_evidence = known.error_cause.map(|_| "protocol");
        self.status.state = state;
        let _ = self
            .events
            .send(Told::Status(Box::new(self.status.clone())));
    }

    /// As it is, again: with what has changed besides its state.
    fn publish_again(&mut self) {
        let known = &self.status.known;
        let (code, cause) = (known.error_code.map(Fault), known.error_cause);
        self.publish(self.status.state, code, cause);
    }

    pub fn fail(&mut self, code: Fault, cause: Option<Cause>) {
        if self.replaced || self.stopping || self.status.state == State::Failed {
            return;
        }
        self.clear_questions();
        let known = &mut self.status.known;
        known.failed_at = Some(moment::now());
        match code.0 {
            "fleet_kiro_auth_required" => known.recovery_state = Some("auth_required_mid_turn"),
            "fleet_kiro_auth_required_load" => known.recovery_state = Some("auth_required_load"),
            _ => (),
        }
        self.publish(State::Failed, Some(code), cause);
        self.refuse_waiting(code);
        self.must_end = true;
    }

    fn refuse_waiting(&mut self, code: Fault) {
        for (_, waiting) in self.waiting.drain() {
            let _ = waiting.answer.send(Err(code));
        }
        self.submitting = false;
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(Err(code));
        }
    }

    pub fn is_ready(&mut self) {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(Ok(()));
        }
    }

    pub fn write(&mut self, packet: &Value) -> Result<(), Fault> {
        self.put(packet, None)
    }

    fn put(&mut self, packet: &Value, written: Option<oneshot::Sender<bool>>) -> Result<(), Fault> {
        let unavailable = Fault("fleet_process_unavailable");
        let input = self.input.as_ref().ok_or(unavailable)?;
        if !self.is_live() {
            return Err(unavailable);
        }
        let text = format!("{packet}\n");
        input.send(Line { text, written }).map_err(|_| unavailable)
    }

    /// To know whether it reached the program.
    pub fn deliver(&mut self, packet: &Value) -> Result<oneshot::Receiver<bool>, Fault> {
        let (written, done) = oneshot::channel();
        self.put(packet, Some(written))?;
        Ok(done)
    }

    pub fn request(
        &mut self,
        method: &'static str,
        params: &Value,
        settles: Settles,
    ) -> Result<(u64, oneshot::Receiver<Heard>), Fault> {
        if self.status.cli == Cli::Kiro {
            self.status.known.acp_method = Some(method);
        }
        self.seq += 1;
        let id = self.seq;
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        let (answer, heard) = oneshot::channel();
        self.waiting.insert(id, Waiting { settles, answer });
        Ok((id, heard))
    }

    pub fn phase(&mut self, phase: &'static str) {
        self.status.known.phase = Some(phase);
        self.status.known.phase_started_at = Some(moment::now());
    }

    /// The output that has been seen is of one turn: another begins without any.
    pub fn turn(&mut self, turn: &str) {
        let known = &mut self.status.known.turn_id;
        if known.as_deref() != Some(turn) {
            self.record.worked_at = None;
            *known = Some(turn.to_owned());
        }
    }

    pub fn current_turn(&self) -> Option<&str> {
        self.status.known.turn_id.as_deref()
    }

    pub fn native(&self) -> Option<&str> {
        let native = self.status.known.native_id.as_deref();
        native.filter(|native| !native.is_empty())
    }

    pub fn has_completed(&self, turn: &str) -> bool {
        self.completed.iter().any(|known| known == turn)
    }

    /// Whether it was not known.
    pub fn complete(&mut self, turn: &str) -> bool {
        let new = !self.has_completed(turn);
        if new {
            self.completed.push_back(turn.to_owned());
        }
        if self.completed.len() > MOST_TURNS {
            self.completed.pop_front();
        }
        new
    }

    /// It must not wait: it is called while the worker is locked.
    pub fn told_by_kiro(&self, info: KiroInfo) {
        self.observer.told_by_kiro(info);
    }

    pub fn says(&mut self, text: &str) {
        self.record.add(Kind::User, text);
    }

    /// The answer to something that was asked, or what the program says by itself.
    fn hear(&mut self, packet: &Value) -> Result<(), Fault> {
        if self.status.cli == Cli::Claude {
            return self.hear_claude(packet);
        }
        if packet.get("id").is_none() || given(&packet["method"]) {
            return match self.status.cli {
                Cli::Kiro => self.hear_kiro(packet),
                _ => self.hear_codex(packet),
            };
        }
        let id = packet["id"].as_u64();
        let Some(waiting) = id.and_then(|id| self.waiting.remove(&id)) else {
            return Ok(());
        };
        let answer = match &packet["error"] {
            error if !given(error) => match &packet["result"] {
                Value::Null => Ok(json!({})),
                result => Ok(result.clone()),
            },
            error => Err(match self.status.cli {
                Cli::Kiro => self.refused_by_kiro(error),
                _ => Fault("fleet_rpc_error"),
            }),
        };
        let answer = match waiting.settles {
            Settles::Nothing => answer,
            Settles::Turn => self.begins(answer),
            Settles::Prompt(turn) => {
                self.ends(&turn, &answer);
                answer
            }
        };
        let _ = waiting.answer.send(answer);
        Ok(())
    }

    fn hear_line(&mut self, line: &[u8]) {
        let odd = |live: &mut Self, kind: &'static str, code: &'static str| {
            live.status.known.packet_bytes = Some(line.len());
            live.status.known.packet_type = Some(kind);
            live.fail(Fault(code), None);
        };
        if line.len() > LONGEST_PACKET {
            return odd(self, "oversized", "fleet_protocol_packet_too_large");
        }
        let text = String::from_utf8_lossy(line);
        if text.trim().is_empty() {
            return;
        }
        let packet = parse(&text).ok().map(|packet| packet.to_serde());
        let Some(packet) = packet.filter(Value::is_object) else {
            return odd(self, "invalid", "fleet_invalid_protocol");
        };
        if self.hear(&packet).is_err() {
            let kind = match (given(&packet["method"]), packet.get("id")) {
                (true, None) => "notification",
                (true, Some(_)) => "request",
                (false, _) => "response",
            };
            odd(self, kind, "fleet_dispatch_failed");
        }
    }
}

/// Whether it says something, as JavaScript understands it.
pub(crate) fn given(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(given) => *given,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

impl Session {
    /// With the process, or without it when it could not begin.
    pub fn begin(
        shared: Arc<Shared>,
        status: Status,
        prompt: &str,
        launched: Option<Launched>,
    ) -> Arc<Self> {
        let (events, told) = mpsc::unbounded_channel();
        let (closing, closed) = watch::channel(false);
        let (leaving, left) = watch::channel(false);
        let (input, lines) = mpsc::unbounded_channel();
        let (reins, process) = match launched {
            Some(launched) => {
                let streams = (
                    launched.input,
                    launched.output,
                    launched.errors,
                    launched.exit,
                );
                (Some(launched.reins), Some(streams))
            }
            None => (None, None),
        };
        let observer = shared.observer.clone();
        let session = Arc::new(Self {
            shared,
            live: Mutex::new(Live {
                status,
                record: Record::new(prompt),
                questions: Vec::new(),
                own: Particular::default(),
                submitting: false,
                ready: None,
                exited: false,
                replaced: false,
                stopping: false,
                must_end: false,
                seq: 0,
                waiting: HashMap::new(),
                completed: VecDeque::new(),
                input: Some(input),
                streams: Vec::new(),
                cleanup: None,
                events,
                observer,
            }),
            reins,
            left,
            closed,
        });
        tokio::spawn(session.clone().tell(told));
        let Some((input, output, errors, exit)) = process else {
            return session;
        };
        let (ended, mut over) = watch::channel(());
        let writer = tokio::spawn(session.clone().feed(input, lines));
        let reader = tokio::spawn(session.clone().listen(output, ended.clone()));
        let worrier = tokio::spawn(session.clone().worry(errors, ended));
        {
            let mut live = session.lock();
            live.streams = vec![
                writer.abort_handle(),
                reader.abort_handle(),
                worrier.abort_handle(),
            ];
        }
        let watched = session.clone();
        tokio::spawn(async move {
            let exit = exit.await.unwrap_or_default();
            let _ = leaving.send(true);
            // The two that read hold the other end.
            let all = async { while over.changed().await.is_ok() {} };
            let _ = timeout(LAST_WORDS, all).await;
            watched.exited(exit).await;
            let all = async { while over.changed().await.is_ok() {} };
            all.await;
            watched.act(|live| {
                if live.stopping && live.status.state == State::Unknown {
                    live.publish(State::Stopped, None, None);
                }
                live.refuse_waiting(Fault("fleet_process_exited"));
            });
            let _ = closing.send(true);
        });
        session
    }

    /// It never was: what `begin` cannot say, because nobody listened yet.
    pub async fn never_began(self: &Arc<Self>) {
        self.act(|live| live.fail(Fault("fleet_spawn_failed"), None));
        self.exited(Exit::default()).await;
    }

    pub fn lock(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes it, and ends its process if it has failed.
    pub fn act<T>(self: &Arc<Self>, change: impl FnOnce(&mut Live) -> T) -> T {
        let mut live = self.lock();
        let done = change(&mut live);
        if std::mem::take(&mut live.must_end) {
            self.end(&mut live);
        }
        done
    }

    pub fn status(&self) -> Status {
        self.lock().status.clone()
    }

    /// One status after another: the next waits until this one is kept.
    async fn tell(self: Arc<Self>, mut told: mpsc::UnboundedReceiver<Told>) {
        while let Some(told) = told.recv().await {
            match told {
                Told::Status(status) => {
                    // It may have had effects before it failed, so it is not told again.
                    if self.shared.observer.changed(*status).await.is_err() {
                        self.lock().status.known.persistence_failed = true;
                    }
                }
                Told::Mark(done) => {
                    let _ = done.send(());
                }
            }
        }
    }

    /// When everything that has been told so far is kept.
    pub async fn kept(&self) {
        let (mark, done) = oneshot::channel();
        let sent = self.lock().events.send(Told::Mark(mark));
        if sent.is_ok() {
            let _ = done.await;
        }
    }

    async fn feed(
        self: Arc<Self>,
        mut input: ChildStdin,
        mut lines: mpsc::UnboundedReceiver<Line>,
    ) {
        while let Some(line) = lines.recv().await {
            let mut written = input.write_all(line.text.as_bytes()).await;
            if written.is_ok() {
                written = input.flush().await;
            }
            if let Some(done) = line.written {
                let _ = done.send(written.is_ok());
            }
            if written.is_err() {
                self.act(|live| live.fail(Fault("fleet_stdin_failed"), None));
                return;
            }
        }
    }

    async fn listen(self: Arc<Self>, mut output: impl AsyncRead + Unpin, _held: watch::Sender<()>) {
        let mut buffer: Vec<u8> = Vec::new();
        let mut piece = vec![0_u8; 65_536];
        while let Ok(read @ 1..) = output.read(&mut piece).await {
            let mut rest = piece.get(..read).unwrap_or_default();
            while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
                let (line, after) = rest.split_at(end);
                rest = after.get(1..).unwrap_or_default();
                buffer.extend_from_slice(line);
                let line = std::mem::take(&mut buffer);
                self.act(|live| {
                    if live.is_live() {
                        live.hear_line(&line);
                    }
                });
            }
            buffer.extend_from_slice(rest);
            if buffer.len() > LONGEST_PACKET {
                let line = std::mem::take(&mut buffer);
                self.act(|live| {
                    if live.is_live() {
                        live.hear_line(&line);
                    }
                });
            }
        }
    }

    async fn worry(self: Arc<Self>, mut errors: impl AsyncRead + Unpin, _held: watch::Sender<()>) {
        let mut piece = vec![0_u8; 8192];
        while let Ok(read @ 1..) = errors.read(&mut piece).await {
            let text = String::from_utf8_lossy(piece.get(..read).unwrap_or_default());
            if let Some(kind) = kind_of_failure(&text) {
                self.lock().status.known.stderr_category = Some(kind);
            }
        }
    }

    async fn exited(self: &Arc<Self>, exit: Exit) {
        self.act(|live| {
            live.exited = true;
            live.status.known.ended = Some(Ended {
                at: moment::now(),
                code: exit.code,
                signal: exit.signal,
            });
            live.fail(Fault("fleet_process_exited"), None);
            // How it ended is part of the last status also when it had failed before.
            live.publish_again();
        });
        self.kept().await;
    }

    /// Asks the process to leave and makes it, in the background and only once.
    fn end(self: &Arc<Self>, live: &mut Live) -> watch::Receiver<bool> {
        if let Some(cleanup) = &live.cleanup {
            return cleanup.clone();
        }
        live.stopping = true;
        live.refuse_waiting(Fault("fleet_process_stopped"));
        // What it was told until now still reaches it.
        live.input = None;
        let (done, cleanup) = watch::channel(false);
        live.cleanup = Some(cleanup.clone());
        let session = self.clone();
        tokio::spawn(async move {
            session.clean().await;
            let _ = done.send(true);
        });
        cleanup
    }

    async fn clean(self: &Arc<Self>) {
        let mut sure = true;
        for order in [Order::Leave, Order::End] {
            sure = self.order(order).await && sure;
            self.wait_closed().await;
        }
        self.act(|live| {
            for stream in live.streams.drain(..) {
                stream.abort();
            }
            let known = &mut live.status.known;
            if live.exited && sure {
                known.cleanup_state = Some("complete");
                known.cleanup_error = None;
                return;
            }
            known.cleanup_state = Some("uncertain");
            known.cleanup_error = Some("fleet_process_identity_unverified");
            if live.status.state == State::Failed {
                live.publish_again();
            }
        });
    }

    async fn wait_closed(&self) {
        let mut closed = self.closed.clone();
        let closed = closed.wait_for(|closed| *closed);
        let _ = timeout(self.shared.timing.shutdown, closed).await;
    }

    /// Whether it was given, or there was nobody to give it to.
    async fn order(&self, order: Order) -> bool {
        if self.lock().exited {
            return true;
        }
        let Some(reins) = &self.reins else {
            return true;
        };
        if !reins.order(order).await {
            // Only once it has ended is there nobody to give it to.
            let mut left = self.left.clone();
            let left = timeout(LAST_WORDS, left.wait_for(|left| *left)).await;
            return left.is_ok_and(|left| left.is_ok());
        }
        let mut live = self.lock();
        let known = &mut live.status.known;
        // The first one is what made it leave.
        if known.hub_signal.is_none() {
            known.hub_signal_order = Some(match known.first_error {
                Some(_) => "after_failure",
                None => "before_failure",
            });
            known.hub_signal = Some(order.signal());
            known.hub_signal_at = Some(moment::now());
        }
        true
    }

    /// Until it is gone, or it is clear that it does not leave.
    pub async fn ended(self: &Arc<Self>) {
        let mut cleanup = {
            let mut live = self.lock();
            self.end(&mut live)
        };
        let _ = cleanup.wait_for(|done| *done).await;
    }

    pub async fn stop(self: &Arc<Self>) -> Status {
        self.ended().await;
        let unsure = |live: &Live| {
            !live.exited && matches!(live.status.state, State::Unknown | State::Failed)
        };
        // Who was already told to leave is only waited for.
        if unsure(&self.lock()) {
            self.wait_closed().await;
        }
        self.act(|live| {
            live.clear_questions();
            live.status.known.turn_id = None;
            // A process that failed and is gone keeps why.
            match (live.exited, live.status.state) {
                (true, State::Failed) => (),
                (true, _) => live.publish(State::Stopped, None, None),
                (false, _) => {
                    live.publish(State::Unknown, Some(Fault("fleet_shutdown_timeout")), None);
                }
            }
        });
        self.kept().await;
        self.status()
    }

    /// The whole of `stop` again for one that did not leave.
    pub async fn stop_again(self: &Arc<Self>) -> Status {
        {
            let mut live = self.lock();
            let unsure = matches!(live.status.state, State::Unknown | State::Failed);
            if !live.exited && unsure && live.cleanup.as_ref().is_some_and(|done| *done.borrow()) {
                live.cleanup = None;
                live.stopping = false;
            }
        }
        self.stop().await
    }

    /// Asks and waits for the answer.
    pub async fn ask(
        self: &Arc<Self>,
        method: &'static str,
        params: &Value,
        limit: Duration,
    ) -> Heard {
        self.asked(method, params, Settles::Nothing, limit).await
    }

    pub async fn asked(
        self: &Arc<Self>,
        method: &'static str,
        params: &Value,
        settles: Settles,
        limit: Duration,
    ) -> Heard {
        let (id, heard) = self.act(|live| live.request(method, params, settles))?;
        match timeout(limit, heard).await {
            Ok(heard) => heard.unwrap_or(Err(Fault("fleet_process_exited"))),
            Err(_) => {
                self.lock().waiting.remove(&id);
                Err(Fault("fleet_protocol_timeout"))
            }
        }
    }
}
