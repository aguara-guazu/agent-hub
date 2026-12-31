//! `calendar-end-reminder.ts` and the clock of the recordings: tells that a recording goes on after
//! its meeting ended, or without anybody talking. It never ends one by itself.

use std::time::Duration;

use super::{Click, Decision, Guarded, Phase, Question, Recordings, State};

/// Below this a track is silent.
const SILENCE: f64 = 0.003;
/// A track of the system without permission opens and gives exact zeros.
const DIGITAL_SILENCE: f64 = 0.00001;
const SILENT_FOR: i64 = 5 * 60_000;
const REPEAT_AFTER: i64 = 10 * 60_000;
const NOTHING_FOR: i64 = 2 * 60_000;

/// One answer for each recording and scheduled end.
struct End {
    id: String,
    at: i64,
    is_answered: bool,
    timer: Option<Guarded>,
    question: Option<Box<dyn Question>>,
}

/// The times are in milliseconds; 0 is never.
#[derive(Default)]
pub(super) struct Reminders {
    heard_at: i64,
    others_heard_at: i64,
    silence_told_at: i64,
    /// Since when the track of the system only gives zeros.
    nothing_since: i64,
    silence: Option<Box<dyn Question>>,
    /// Which question about the silence is the one of now.
    silences: u64,
    end: Option<End>,
}

fn is_shown(question: Option<&dyn Question>) -> bool {
    question.is_some_and(|question| !question.is_closed())
}

impl Reminders {
    pub fn since(now: i64) -> Self {
        Self {
            heard_at: now,
            nothing_since: now,
            ..Self::default()
        }
    }

    pub fn close_silence(&mut self) {
        self.silence = None;
    }

    pub fn hear(&mut self, mic: Option<f64>, system: Option<f64>, now: i64) {
        let (mic, system) = (mic.unwrap_or_default(), system.unwrap_or_default());
        if mic > SILENCE || system > SILENCE {
            self.heard_at = now;
        }
        if system > SILENCE {
            self.others_heard_at = now;
        }
        if system > DIGITAL_SILENCE {
            self.nothing_since = 0;
        }
    }
}

impl Recordings {
    /// Tells the offers that open now and looks at the recording in course.
    pub(super) fn look(&self) {
        let mut state = self.state();
        if self.0.parts.host.is_leaving() || !state.offers.is_enabled() {
            return;
        }
        let now = self.now();
        if !state.is_active() {
            for event in state.offers.due(now) {
                self.tell_offer(&state, &event);
            }
        }
        if state.current.phase == Phase::Recording {
            self.remind_end(&mut state);
            self.remind_silence(&mut state, now);
            let since = state.reminders.nothing_since;
            if since != 0 && now - since > NOTHING_FOR {
                state.reminders.nothing_since = 0;
                let title = self.say("recording.systemSilentTitle");
                let body = self.say("recording.systemSilentBody");
                self.tell_with(&state, title, body, Click::Nothing);
            }
        }
        self.publish(&mut state);
    }

    fn tell_offer(&self, state: &State, event: &super::Event) {
        let texts = &self.0.parts.texts;
        let title = self.or_untitled(event.title());
        let title = texts.text("recording.offerTitle", &[("title", &title)]);
        let start = hub_js::parse_date(event.start());
        let time = start.map_or_else(String::new, |start| texts.hour(start));
        let platform = event.optional("platform");
        let body = match platform.filter(|platform| !platform.is_empty()) {
            Some(platform) => {
                let values = [("time", &*time), ("platform", &platform)];
                texts.text("recording.offerBodyPlatform", &values)
            }
            None => texts.text("recording.offerBody", &[("time", &time)]),
        };
        self.tell_with(state, title, body, Click::Home);
    }

    fn or_untitled(&self, title: &str) -> String {
        match title {
            "" => self.say("recording.untitled"),
            title => title.to_owned(),
        }
    }

    /// Asks whether to go on, in a window that stays until it is answered.
    fn ask(
        &self,
        state: &State,
        [title, body]: [&str; 2],
        decide: impl Fn(&Self, Decision) + Send + Sync + 'static,
    ) -> Result<Box<dyn Question>, String> {
        let name = self.or_untitled(state.current.title.as_deref().unwrap_or_default());
        let body = self.0.parts.texts.text(body, &[("title", &name)]);
        let own = std::sync::Arc::downgrade(&self.0);
        let decide = move |decision| {
            if let Some(own) = own.upgrade() {
                decide(&Self(own), decision);
            }
        };
        let host = &self.0.parts.host;
        host.ask(self.say(title), body, Box::new(decide))
    }

    fn stop_soon(&self) {
        let own = self.clone();
        tokio::spawn(async move { own.stop_and_tell().await });
    }

    fn remind_silence(&self, state: &mut State, now: i64) {
        let known = &mut state.reminders;
        let are_others = known.others_heard_at != 0;
        let heard_at = if are_others {
            known.others_heard_at
        } else {
            known.heard_at
        };
        if now - heard_at < SILENT_FOR {
            known.close_silence();
            return;
        }
        let end = known.end.as_ref().and_then(|end| end.question.as_deref());
        if is_shown(end)
            || is_shown(known.silence.as_deref())
            || now - known.silence_told_at < REPEAT_AFTER
        {
            return;
        }
        known.silences += 1;
        let (id, number) = (state.current.id.clone(), known.silences);
        let body = match are_others {
            true => "recording.remoteSilenceBody",
            false => "recording.silenceBody",
        };
        let decide = move |own: &Self, decision| {
            let mut state = own.state();
            let known = &state.reminders;
            let is_current = known.silence.is_some() && known.silences == number;
            if !is_current || !state.current.is_recording(&id) {
                return;
            }
            state.reminders.silence_told_at = own.now();
            state.reminders.close_silence();
            if decision == Decision::Stop {
                own.stop_soon();
            }
        };
        match self.ask(state, ["recording.silenceTitle", body], decide) {
            Ok(question) => state.reminders.silence = Some(question),
            Err(error) => self.log(&format!(
                "[recording] no se pudo mostrar el recordatorio de silencio: {error}"
            )),
        }
    }

    /// Waits for the scheduled end, or asks when it passed. After a sleep the time of now decides.
    pub(super) fn remind_end(&self, state: &mut State) {
        let current = &state.current;
        let has_event = current.event_id.as_ref().is_some_and(|id| !id.is_empty());
        let at = current
            .scheduled_end
            .as_deref()
            .and_then(hub_js::parse_date);
        let at = at.filter(|_| has_event && current.phase == Phase::Recording);
        let Some(at) = at else {
            state.reminders.end = None;
            return;
        };
        let id = current.id.clone();
        let is_same = |end: &End| end.id == id && end.at == at;
        if !state.reminders.end.as_ref().is_some_and(is_same) {
            state.reminders.end = Some(End {
                id: id.clone(),
                at,
                is_answered: false,
                timer: None,
                question: None,
            });
        }
        let left = at - self.now();
        let Some(end) = state.reminders.end.as_mut().filter(|end| !end.is_answered) else {
            return;
        };
        if left > 0 {
            end.timer.get_or_insert_with(|| self.wake_after(left));
            return;
        }
        end.timer = None;
        if is_shown(end.question.as_deref()) {
            return;
        }
        state.reminders.close_silence();
        let decide = move |own: &Self, decision| own.answer_end(&id, at, decision);
        let texts = ["recording.endedTitle", "recording.endedBody"];
        match (self.ask(state, texts, decide), state.reminders.end.as_mut()) {
            (Ok(question), Some(end)) => end.question = Some(question),
            // The next look tries again without cutting the audio.
            (Err(error), _) => self.log(&format!(
                "[recording] no se pudo mostrar el aviso de fin programado: {error}"
            )),
            _ => {}
        }
    }

    fn wake_after(&self, left: i64) -> Guarded {
        let own = std::sync::Arc::downgrade(&self.0);
        let left = Duration::from_millis(left.unsigned_abs());
        Guarded(tokio::spawn(async move {
            tokio::time::sleep(left).await;
            if let Some(own) = own.upgrade() {
                let own = Self(own);
                let mut state = own.state();
                if let Some(end) = state.reminders.end.as_mut() {
                    end.timer = None;
                }
                own.remind_end(&mut state);
            }
        }))
    }

    fn answer_end(&self, id: &str, at: i64, decision: Decision) {
        let mut state = self.state();
        let now = self.now();
        let is_recording = state.current.is_recording(id);
        let end = state.reminders.end.as_mut();
        let end = end.filter(|end| end.id == id && end.at == at && !end.is_answered);
        let Some(end) = end.filter(|_| is_recording) else {
            return;
        };
        end.is_answered = true;
        end.question = None;
        match decision {
            Decision::Stop => self.stop_soon(),
            Decision::Continue => state.reminders.silence_told_at = now,
        }
    }
}
