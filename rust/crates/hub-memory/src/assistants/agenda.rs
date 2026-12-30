//! The meetings ahead: whether the owner is busy and which projects they bring closer.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use hub_js::{JsValue, iso_string, parse_date, stringify};
use hub_store::{Param, Transaction};
use icu_normalizer::DecomposingNormalizerBorrowed;
use regress::Regex;

use crate::Error;
use crate::connectors::calendar_window::{
    CalendarAvailability, CalendarWindow, occupies_calendar, personal_calendar,
};
use crate::data::{Data, list, string, to_text, truthy};
use crate::error::Result;
use crate::module::Reply;
use crate::sql::{json, text};
use crate::store::Store;

const DAY_MS: i64 = 86_400_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upcoming {
    pub title: String,
    pub minutes: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Agenda {
    pub busy: bool,
    /// The closest meeting of each project.
    pub upcoming: HashMap<String, Upcoming>,
    /// Some calendar could not be confirmed.
    pub unverified: bool,
}

impl Agenda {
    /// The weight each project adds to the urgency of its cases.
    pub fn weights(&self) -> JsValue {
        let entry = |(project, event): (&String, &Upcoming)| {
            let weight = proximity(Some(event));
            (project.as_str().into(), JsValue::Number(weight))
        };
        JsValue::Object(self.upcoming.iter().map(entry).collect())
    }
}

pub fn proximity(event: Option<&Upcoming>) -> f64 {
    match event {
        None => 0.0,
        Some(event) if event.minutes <= 30 => 24.0,
        Some(event) if event.minutes <= 120 => 14.0,
        Some(event) if event.minutes <= 240 => 6.0,
        Some(_) => 2.0,
    }
}

/// The calendars as they are now.
pub trait ReadCalendar: Send + Sync {
    fn read(&self, now: i64) -> Reply<'_, CalendarWindow, Error>;
}

impl ReadCalendar for CalendarAvailability {
    fn read(&self, now: i64) -> Reply<'_, CalendarWindow, Error> {
        Box::pin(CalendarAvailability::read(self, now))
    }
}

/// The words of a title, padded so that one name is found inside another.
fn words(value: &str) -> String {
    static SEPARATORS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^[\p{L}\p{N}]$", "u").ok());
    static MARKS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::with_flags(r"^\p{M}$", "u").ok());
    let is = |pattern: &Option<Regex>, c: char| {
        let mut buffer = [0; 4];
        let text = c.encode_utf8(&mut buffer);
        pattern.as_ref().is_some_and(|p| p.find(text).is_some())
    };
    let decomposed = DecomposingNormalizerBorrowed::new_nfkd().normalize(value);
    let plain: String = decomposed.chars().filter(|c| !is(&MARKS, *c)).collect();
    let lower = plain.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c| !is(&SEPARATORS, c))
        .filter(|word| !word.is_empty())
        .collect();
    format!(" {} ", words.join(" "))
}

struct Slot {
    key: String,
    title: String,
    start: String,
    end: Option<String>,
    projects: Vec<String>,
    mine: bool,
}

struct Remembered {
    rows: Vec<JsValue>,
    projects: Vec<(String, String)>,
    links: HashMap<String, Vec<String>>,
}

fn remembered(sql: &Transaction<'_>, now: i64, connections: bool) -> Result<Remembered> {
    let query = "SELECT e.id,e.title,e.data,s.connector_id,s.provider FROM entities e JOIN sources s ON s.entity_id=e.id
      LEFT JOIN connectors c ON c.id=s.connector_id WHERE e.kind='event' AND s.status='active'
      AND (s.provider<>'google' OR ($3=1 AND (s.connector_id IS NULL OR c.enabled=1)))
      AND julianday(coalesce(json_extract(e.data,'$.scheduled_start.dateTime'), e.data->>'occurred_at'))<=julianday($2)
      AND julianday(coalesce(json_extract(e.data,'$.scheduled_end.dateTime'),e.data->>'ended_at',e.data->>'occurred_at'))>=julianday($1)";
    let time = |at: i64| Param::from(iso_string(at).unwrap_or_default());
    let params = [time(now), time(now + DAY_MS), connections.into()];
    let rows = sql
        .query(query, &params)?
        .iter()
        .map(json)
        .collect::<Result<Vec<_>>>()?;
    let query = "SELECT id,title FROM entities WHERE kind='project' AND data->>'merged_into' IS NULL AND data->>'memory_state' IS NOT 'archived' AND id NOT IN (SELECT project_id FROM archived_projects)";
    let projects = sql
        .query(query, &[])?
        .iter()
        .map(|row| (text(row, "id"), text(row, "title")))
        .collect();
    let mut links: HashMap<String, Vec<String>> = HashMap::new();
    if !rows.is_empty() {
        let query = "SELECT from_id,to_id FROM links WHERE type='project' AND from_id IN (SELECT value FROM json_each($1))";
        let ids = list(rows.iter().filter_map(|row| string(row.get("id"))));
        for row in sql.query(query, &[ids])? {
            let projects = links.entry(text(&row, "from_id")).or_default();
            projects.push(text(&row, "to_id"));
        }
    }
    Ok(Remembered {
        rows,
        projects,
        links,
    })
}

/// `value` unless it is missing or `null`.
fn given(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|v| **v != JsValue::Null)
}

fn put(slots: &mut Vec<Slot>, slot: Slot) {
    match slots.iter_mut().find(|known| known.key == slot.key) {
        Some(known) => *known = slot,
        None => slots.push(slot),
    }
}

/// A busy calendar is personal; the project is only needed to prioritize the related work.
/// `evaluated_at` is read once the calendars answered.
pub async fn notification_agenda(
    store: &Store,
    now: i64,
    connections: bool,
    live: Option<Arc<dyn ReadCalendar>>,
    evaluated_at: impl Fn() -> i64,
) -> Result<Agenda> {
    let memory = store
        .read(move |sql| remembered(sql, now, connections))
        .await?;
    let remote = match live.filter(|_| connections) {
        Some(live) => live.read(now).await.unwrap_or_else(|_| CalendarWindow {
            unverified: true,
            ..CalendarWindow::default()
        }),
        None => CalendarWindow::default(),
    };
    let verified: HashSet<&str> = remote.calendars.iter().map(String::as_str).collect();
    let mut by_key: HashMap<String, Vec<String>> = HashMap::new();
    let mut slots: Vec<Slot> = Vec::new();
    for row in &memory.rows {
        let id = string(row.get("id")).unwrap_or_default();
        let data = Data::new(row.get("data"));
        let ids = memory.links.get(&id).cloned().unwrap_or_default();
        let google = string(row.get("provider")).as_deref() == Some("google");
        let part = |value: Option<&JsValue>| value.cloned().unwrap_or(JsValue::Null);
        let calendar = [part(row.get("connector_id")), part(data.get("calendar"))];
        let key = if google {
            let mut parts = calendar.to_vec();
            parts.push(part(data.get("event_id")));
            stringify(&JsValue::Array(parts))
        } else {
            id
        };
        by_key.insert(key.clone(), ids.clone());
        if google && verified.contains(stringify(&JsValue::Array(calendar.to_vec())).as_str()) {
            continue;
        }
        let mut event = data.clone();
        match data.get("scheduled_start") {
            Some(start) => event.put("start".into(), start.clone()),
            None => drop(event.remove("start")),
        }
        if !occupies_calendar(event.value()) {
            continue;
        }
        let time = |key: &str| data.get(key).and_then(|at| given(at.get("dateTime")));
        let start = time("scheduled_start").or_else(|| given(data.get("occurred_at")));
        let end = time("scheduled_end").or_else(|| given(data.get("ended_at")));
        let calendar = data.get("calendar").filter(|c| truthy(Some(c)));
        let calendar = calendar.map_or_else(|| "primary".to_owned(), to_text);
        let slot = Slot {
            key,
            title: string(row.get("title")).unwrap_or_default(),
            start: start.map(to_text).unwrap_or_default(),
            end: end.map(to_text),
            projects: ids,
            mine: !google || personal_calendar(&calendar, data.value(), None),
        };
        put(&mut slots, slot);
    }
    for slot in &remote.slots {
        let field = |name: &str| string(slot.get(name)).unwrap_or_default();
        let key = field("key");
        let known = by_key.get(&key).filter(|ids| !ids.is_empty());
        let projects = known
            .cloned()
            .unwrap_or_else(|| Data::new(Some(slot)).strings("projects"));
        put(
            &mut slots,
            Slot {
                key,
                title: field("title"),
                start: field("start"),
                end: string(slot.get("end")),
                projects,
                mine: truthy(slot.get("mine")),
            },
        );
    }
    let at = evaluated_at();
    let mut agenda = Agenda {
        unverified: remote.unverified,
        ..Agenda::default()
    };
    for slot in slots {
        let start = parse_date(&slot.start);
        let end = slot.end.as_deref().and_then(parse_date);
        if slot.mine && start.is_some_and(|s| s <= at) && end.is_some_and(|e| at < e) {
            agenda.busy = true;
        }
        let Some(start) = start.filter(|s| slot.mine && *s >= at && *s <= at + DAY_MS) else {
            continue;
        };
        let mut ids = slot.projects;
        if ids.is_empty() {
            let name = words(&slot.title);
            let named = memory.projects.iter().filter(|(_, title)| {
                super::trimmed(title).encode_utf16().count() >= 3 && name.contains(&words(title))
            });
            let named: Vec<&String> = named.map(|(id, _)| id).collect();
            if let [only] = named.as_slice() {
                ids = vec![(*only).clone()];
            }
        }
        let minutes = (start - at + 59_999).div_euclid(60_000);
        for id in ids {
            let closer = agenda
                .upcoming
                .get(&id)
                .is_none_or(|known| minutes < known.minutes);
            if closer {
                let title = slot.title.clone();
                agenda.upcoming.insert(id, Upcoming { title, minutes });
            }
        }
    }
    Ok(agenda)
}
