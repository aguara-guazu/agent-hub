//! Calendar events of the next hours that will not produce a provider transcript, read ahead of
//! the calendar sync and kept in the process: nothing is stored for an event that has not happened.

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::Transaction;
use regress::Regex;
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex;

use crate::cancel::Cancel;
use crate::connectors::calendar_window::calendar_events;
use crate::connectors::google_auth::GoogleAuth;
use crate::connectors::http::{Login, Pages, ProviderHttp, Web};
use crate::data::{head, js, object, string, to_text, truthy};
use crate::error::Result;
use crate::projects::sources;
use crate::sql::text;
use crate::store::Store;

const LOOKAHEAD_MS: i64 = 12 * 60 * 60_000;
const LOOKBEHIND_MS: i64 = 3 * 60 * 60_000;
const CACHE_MS: i64 = 60_000;
const RETRY_MS: i64 = 30_000;

fn regex(pattern: &str) -> Option<Regex> {
    Regex::with_flags(pattern, "i").ok()
}

static PLATFORMS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (
            r#"\bteams\.(?:(?:microsoft|live)\.com|cloud\.microsoft)(?=[/:?#\s"'<>]|$)"#,
            "Microsoft Teams",
        ),
        (r"zoom\.us\/", "Zoom"),
        (r"webex\.com", "Webex"),
        (r"meet\.jit\.si", "Jitsi"),
        (r"whereby\.com", "Whereby"),
        (r"gotomeeting\.com|goto\.com\/meeting", "GoTo Meeting"),
    ]
    .into_iter()
    .filter_map(|(pattern, name)| Some((regex(pattern)?, name)))
    .collect()
});
static MEET: LazyLock<Option<Regex>> = LazyLock::new(|| regex(r"\bmeet\.google\.com\/"));

#[derive(Clone)]
struct Event {
    connector: String,
    calendar: String,
    id: String,
    start: String,
    end: String,
    value: JsValue,
}

#[derive(Default)]
struct Cache {
    /// When `events` was read, in Unix milliseconds.
    at: Option<i64>,
    events: Vec<Event>,
    verified: Vec<(String, String)>,
}

struct Account {
    id: String,
    calendars: Vec<String>,
}

/// The reader of the next meetings. Concurrent requests share one read.
pub struct Upcoming {
    store: Store,
    google: Arc<GoogleAuth>,
    web: Arc<dyn Web>,
    cache: Mutex<Cache>,
}

fn entries(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

/// `value || ""` of the places of an event where the link of a call can be.
fn places(event: &JsValue) -> Vec<String> {
    let conference = event.get("conferenceData");
    let links = entries(conference.and_then(|data| data.get("entryPoints")));
    let links = links.iter().map(|entry| entry.get("uri"));
    [event.get("location"), event.get("description")]
        .into_iter()
        .chain(links)
        .filter(|place| truthy(*place))
        .filter_map(|place| place.map(to_text))
        .collect()
}

fn platform(event: &JsValue) -> Option<JsValue> {
    let joined = places(event).join("\n");
    let known = PLATFORMS
        .iter()
        .find(|(pattern, _)| pattern.find(&joined).is_some());
    if let Some((_, name)) = known {
        return Some(js(*name));
    }
    let conference = event.get("conferenceData")?;
    let video = entries(conference.get("entryPoints")).iter().any(|entry| {
        string(entry.get("entryPointType")).as_deref() == Some("video") && truthy(entry.get("uri"))
    });
    video.then(|| {
        let solution = conference.get("conferenceSolution");
        let name = solution.and_then(|solution| solution.get("name"));
        let name = name.filter(|name| truthy(Some(name))).map(to_text);
        JsValue::String(head(name.as_deref().unwrap_or("Video"), 40))
    })
}

/// A real meeting with other people that Google Meet will not transcribe.
fn recordable(event: &JsValue) -> bool {
    let is = |name: &str, value: &str| string(event.get(name)).as_deref() == Some(value);
    let timed = |name: &str| truthy(event.get(name).and_then(|at| at.get("dateTime")));
    let skipped = ["focusTime", "outOfOffice", "workingLocation", "birthday"];
    if is("status", "cancelled")
        || !timed("start")
        || !timed("end")
        || skipped.iter().any(|kind| is("eventType", kind))
    {
        return false;
    }
    let meets = |place: &String| MEET.as_ref().is_some_and(|meet| meet.find(place).is_some());
    if truthy(event.get("hangoutLink")) || places(event).iter().any(meets) {
        return false;
    }
    let attendees = entries(event.get("attendees"));
    let declined = attendees.iter().any(|attendee| {
        truthy(attendee.get("self"))
            && string(attendee.get("responseStatus")).as_deref() == Some("declined")
    });
    if declined {
        return false;
    }
    let others = attendees
        .iter()
        .any(|attendee| !truthy(attendee.get("self")) && !truthy(attendee.get("resource")));
    others || platform(event).is_some()
}

fn attendee(found: &JsValue) -> JsValue {
    let mut entries = Vec::new();
    let email = string(found.get("email")).filter(|email| email.contains('@'));
    if let Some(email) = email {
        entries.push(("email".into(), js(hub_js::lower(&email).into_owned())));
    }
    for (from, to, units) in [
        ("displayName", "name", 300),
        ("self", "self", 0),
        ("responseStatus", "response", 40),
    ] {
        let value = found.get(from).filter(|value| truthy(Some(value)));
        let Some(value) = value else { continue };
        let kept = match units {
            0 => JsValue::Bool(true),
            units => JsValue::String(head(&to_text(value), units)),
        };
        entries.push((to.into(), kept));
    }
    JsValue::Object(entries)
}

fn moment(event: &JsValue, name: &str) -> Result<String> {
    let at = event.get(name).and_then(|at| at.get("dateTime"));
    at.and_then(|at| parse_date(&to_text(at)))
        .and_then(iso_string)
        .ok_or_else(|| ContractError::internal().into())
}

fn upcoming_event(connector: &str, calendar: &str, event: &JsValue) -> Result<Event> {
    let id = event
        .get("id")
        .map_or_else(|| "undefined".to_owned(), to_text);
    let digest = Sha256::digest(format!("{connector}|{calendar}|{id}").as_bytes());
    let key: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (start, end) = (moment(event, "start")?, moment(event, "end")?);
    let title = event
        .get("summary")
        .filter(|title| **title != JsValue::Null);
    let title = title.map(to_text).unwrap_or_default();
    let attendees = entries(event.get("attendees"))
        .iter()
        .filter(|found| !truthy(found.get("resource")))
        .take(500)
        .map(attendee)
        .collect();
    let value = object([
        ("key", js(key)),
        ("connector_id", js(connector)),
        ("calendar", js(calendar)),
        ("event_id", js(id.as_str())),
        ("title", JsValue::String(head(&title, 500))),
        ("start", js(start.as_str())),
        ("end", js(end.as_str())),
        ("platform", platform(event).unwrap_or(JsValue::Null)),
        ("attendees", JsValue::Array(attendees)),
    ]);
    Ok(Event {
        connector: connector.to_owned(),
        calendar: calendar.to_owned(),
        id,
        start,
        end,
        value,
    })
}

/// The events of a calendar that could not be read: the ones of the previous answer and, for the
/// rest, the originals the sync kept.
fn kept(
    sql: &Transaction<'_>,
    directory: &std::path::Path,
    account: &str,
    calendar: &str,
    previous: &[Event],
    (from, to): (&str, &str),
) -> Result<Vec<Event>> {
    let mut found: Vec<Event> = previous
        .iter()
        .filter(|event| {
            event.connector == account && event.calendar == calendar && event.end.as_str() > from
        })
        .cloned()
        .collect();
    let rows = sql.query(
        "SELECT e.data->>'event_id' AS id,s.current_version_id AS version,e.data->>'status' AS \
         status FROM sources s JOIN entities e ON e.id=s.entity_id WHERE s.provider='google' AND \
         s.account=$1 AND e.kind='event' AND e.data->>'calendar'=$2 AND \
         julianday(e.data->'scheduled_end'->>'dateTime')>julianday($3) AND \
         julianday(e.data->'scheduled_start'->>'dateTime')<julianday($4)",
        &[account.into(), calendar.into(), from.into(), to.into()],
    )?;
    for row in &rows {
        let id = text(row, "id");
        if text(row, "status") == "cancelled" {
            found.retain(|event| event.id != id);
            continue;
        }
        if found.iter().any(|event| event.id == id) {
            continue;
        }
        let saved = sources::original(sql, directory, &text(row, "version")).ok();
        let original = saved.as_ref().and_then(|saved| saved.get("original"));
        if let Some(original) = original.filter(|original| recordable(original)) {
            found.push(upcoming_event(account, calendar, original)?);
        }
    }
    Ok(found)
}

impl Upcoming {
    pub fn new(store: Store, google: Arc<GoogleAuth>, web: Arc<dyn Web>) -> Self {
        Self {
            store,
            google,
            web,
            cache: Mutex::default(),
        }
    }

    /// The events and the calendars that answered, read at most once a minute. A failed read keeps
    /// the previous events and is tried again after half a minute.
    pub async fn list(&self) -> (JsValue, JsValue) {
        let mut cache = self.cache.lock().await;
        let now = self.store.context.clock.now_ms();
        if cache.at.is_none_or(|at| now - at >= CACHE_MS) {
            match self.load(now, &cache.events).await {
                Ok((events, verified)) => {
                    *cache = Cache {
                        at: Some(self.store.context.clock.now_ms()),
                        events,
                        verified,
                    };
                }
                Err(_) => {
                    cache.verified.clear();
                    cache.at = Some(self.store.context.clock.now_ms() - CACHE_MS + RETRY_MS);
                }
            }
        }
        let events = cache.events.iter().map(|event| event.value.clone());
        let verified = cache.verified.iter().map(|(connector, calendar)| {
            object([
                ("connector_id", js(connector.as_str())),
                ("calendar", js(calendar.as_str())),
            ])
        });
        (
            JsValue::Array(events.collect()),
            JsValue::Array(verified.collect()),
        )
    }

    async fn accounts(&self) -> Result<Vec<Account>> {
        self.store
            .read(|sql| {
                let query =
                    "SELECT id,config FROM connectors WHERE provider='google' AND enabled=1";
                let mut accounts = Vec::new();
                for row in sql.query(query, &[])? {
                    let config = row.json("config")?.cloned().unwrap_or(JsValue::Null);
                    if config.get("calendar_enabled") == Some(&JsValue::Bool(false)) {
                        continue;
                    }
                    let configured = entries(config.get("calendars"));
                    let calendars = match configured.is_empty() {
                        true => vec!["primary".to_owned()],
                        false => configured.iter().map(to_text).collect(),
                    };
                    accounts.push(Account {
                        id: text(&row, "id"),
                        calendars,
                    });
                }
                Ok(accounts)
            })
            .await
    }

    async fn read(
        &self,
        token: &str,
        account: &str,
        calendar: &str,
        (from, to): (&str, &str),
    ) -> Result<Vec<Event>> {
        let headers = [("Authorization", format!("Bearer {}", token))];
        let http = ProviderHttp::new(self.web.clone(), Cancel::never());
        let url = calendar_events(calendar, from, to)?;
        let mut pages = Pages::new(&http, url, Login::Headers(&headers), "items");
        let mut found = Vec::new();
        let failed = |_| ContractError::internal();
        while let Some(events) = pages.next().await.map_err(failed)? {
            for event in events.iter().filter(|event| recordable(event)) {
                found.push(upcoming_event(account, calendar, event)?);
            }
        }
        Ok(found)
    }

    async fn load(
        &self,
        now: i64,
        previous: &[Event],
    ) -> Result<(Vec<Event>, Vec<(String, String)>)> {
        let outside = ContractError::internal;
        let from = iso_string(now - LOOKBEHIND_MS).ok_or_else(outside)?;
        let to = iso_string(now + LOOKAHEAD_MS).ok_or_else(outside)?;
        let (mut events, mut verified) = (Vec::new(), Vec::new());
        for account in self.accounts().await? {
            let token = self.google.token(&account.id, None).await.ok();
            for calendar in &account.calendars {
                let live = match &token {
                    Some(token) => {
                        let window = (from.as_str(), to.as_str());
                        self.read(token.expose(), &account.id, calendar, window)
                            .await
                    }
                    None => Err(ContractError::internal().into()),
                };
                match live {
                    Ok(live) => {
                        events.extend(live);
                        verified.push((account.id.clone(), calendar.clone()));
                    }
                    Err(_) => {
                        let directory = self.store.context.directory.clone();
                        let (id, calendar) = (account.id.clone(), calendar.clone());
                        let (from, to) = (from.clone(), to.clone());
                        let previous = previous.to_vec();
                        let fallback = self.store.read(move |sql| {
                            let window = (from.as_str(), to.as_str());
                            kept(sql, &directory, &id, &calendar, &previous, window)
                        });
                        events.extend(fallback.await?);
                    }
                }
            }
        }
        events.sort_by(|a, b| a.start.cmp(&b.start));
        Ok((events, verified))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_description_without_a_link_is_read_once() {
        let text = format!(r#"{{"description":"{}"}}"#, "a".repeat(200_000));
        let event = hub_js::parse(&text).unwrap();
        let from = Instant::now();
        assert!(platform(&event).is_none());
        assert!(from.elapsed() < Duration::from_secs(10));
        let event = hub_js::parse(r#"{"location":"https://us02web.Zoom.us/j/1"}"#).unwrap();
        assert!(platform(&event).is_some());
    }
}
