//! `recording-offers.ts`: the next meetings that will have no transcription, when each is offered
//! and which one a recording belongs to. Nothing here starts a recording.

use std::collections::HashSet;

use serde_json::{Map, Value};

/// After its beginning a meeting is still offered: to arrive late is usual.
const LATE: f64 = 15.0 * 60_000.0;

/// An event of the calendar as the core gives it, kept whole beside the audio.
#[derive(Clone, Debug, PartialEq)]
pub struct Event(Map<String, Value>);

/// In milliseconds, `NaN` for what is not a time.
#[allow(clippy::cast_precision_loss)]
fn instant(text: &str) -> f64 {
    hub_js::parse_date(text).map_or(f64::NAN, |millis| millis as f64)
}

impl Event {
    pub fn read(value: &Value) -> Option<Self> {
        value.as_object().cloned().map(Self)
    }

    fn text(&self, name: &str) -> &str {
        let text = self.0.get(name).and_then(Value::as_str);
        text.unwrap_or_default()
    }

    pub fn key(&self) -> &str {
        self.text("key")
    }

    pub fn title(&self) -> &str {
        self.text("title")
    }

    pub fn start(&self) -> &str {
        self.text("start")
    }

    /// `event_id`, `end` or `platform`.
    pub fn optional(&self, name: &str) -> Option<String> {
        let text = self.0.get(name).and_then(Value::as_str);
        text.map(str::to_owned)
    }

    /// How many others were invited.
    pub fn others(&self) -> usize {
        let attendees = self.0.get("attendees").and_then(Value::as_array);
        let own = |attendee: &&Value| attendee.get("self") == Some(&Value::Bool(true));
        attendees.map_or(0, |all| all.iter().filter(|one| !own(one)).count())
    }

    pub fn to_value(&self) -> Value {
        Value::Object(self.0.clone())
    }

    /// Without the key, which is only of the offers.
    pub fn stored(&self) -> Value {
        let mut event = self.0.clone();
        event.shift_remove("key");
        Value::Object(event)
    }

    fn calendar(&self) -> (&str, &str) {
        (self.text("connector_id"), self.text("calendar"))
    }
}

pub struct Offers {
    enabled: bool,
    notifies: bool,
    /// How long before its beginning a meeting is offered.
    lead: f64,
    events: Vec<Event>,
    /// The calendars that were read well the last time.
    verified: Vec<Event>,
    announced: HashSet<String>,
    dismissed: HashSet<String>,
    accepted: HashSet<String>,
}

impl Default for Offers {
    /// Off until the core tells the preference.
    fn default() -> Self {
        Self {
            enabled: false,
            notifies: true,
            lead: 120_000.0,
            events: Vec::new(),
            verified: Vec::new(),
            announced: HashSet::new(),
            dismissed: HashSet::new(),
            accepted: HashSet::new(),
        }
    }
}

/// Whether a preference is on: it is when it is not told.
pub fn is_on(settings: Option<&Value>, name: &str) -> bool {
    let value = settings.and_then(|settings| settings.get(name));
    value.and_then(Value::as_bool).unwrap_or(true)
}

impl Offers {
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn enable(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.events.clear();
            self.verified.clear();
        }
    }

    /// Takes `GET /api/memory/recordings/upcoming`.
    pub fn update(&mut self, answer: &Value) {
        let settings = answer.get("settings");
        self.enable(is_on(settings, "enabled"));
        if !self.enabled {
            return;
        }
        self.notifies = is_on(settings, "notify");
        let lead = settings.and_then(|settings| settings.get("lead_minutes")?.as_f64());
        self.lead = lead.unwrap_or(2.0) * 60_000.0;
        let read = |name: &str| {
            let list = answer.get(name).and_then(Value::as_array);
            list.into_iter().flatten().filter_map(Event::read)
        };
        self.events.clear();
        for event in read("events").filter(|event| !event.start().is_empty()) {
            match self.events.iter_mut().find(|old| old.key() == event.key()) {
                Some(old) => *old = event,
                None => self.events.push(event),
            }
        }
        self.verified = read("verifiedCalendars").collect();
    }

    pub fn get(&self, key: &str) -> Option<&Event> {
        self.events.iter().find(|event| event.key() == key)
    }

    /// Whether the calendar of an event was read well the last time, so that its absence means that
    /// it is no longer there.
    pub fn knows_calendar_of(&self, event: &Event) -> bool {
        let mut known = self.verified.iter();
        known.any(|calendar| calendar.calendar() == event.calendar())
    }

    /// The meetings that a recording that began then may be of, even if the calendar arrived later.
    #[allow(clippy::cast_precision_loss)]
    pub fn at(&self, began: i64) -> Vec<Event> {
        let began = began as f64;
        let (mut active, mut upcoming) = (Vec::new(), Vec::new());
        for event in &self.events {
            let (start, end) = (instant(event.start()), instant(event.text("end")));
            let is_over = !(start < end && began < end);
            if is_over || self.dismissed.contains(event.key()) {
                continue;
            }
            if start <= began {
                active.push(event.clone());
            } else if start - began <= self.lead {
                upcoming.push(event.clone());
            }
        }
        active.append(&mut upcoming);
        active
    }

    /// The meetings that may be recorded now.
    #[allow(clippy::cast_precision_loss)]
    pub fn open(&self, now: i64) -> impl Iterator<Item = &Event> {
        let now = now as f64;
        self.events.iter().filter(move |event| {
            let (key, end) = (event.key(), event.text("end"));
            let start = instant(event.start());
            let is_before_end = end.is_empty() || now <= instant(end);
            !self.dismissed.contains(key)
                && !self.accepted.contains(key)
                && now >= start - self.lead
                && now <= start + LATE
                && is_before_end
        })
    }

    /// The ones that were not told yet. Each is given once.
    pub fn due(&mut self, now: i64) -> Vec<Event> {
        if !self.notifies {
            return Vec::new();
        }
        let fresh = self
            .open(now)
            .filter(|event| !self.announced.contains(event.key()));
        let fresh: Vec<Event> = fresh.cloned().collect();
        self.announced
            .extend(fresh.iter().map(|event| event.key().to_owned()));
        fresh
    }

    pub fn dismiss(&mut self, key: &str) {
        self.dismissed.insert(key.to_owned());
    }

    pub fn accept(&mut self, key: &str) {
        self.accepted.insert(key.to_owned());
    }
}
