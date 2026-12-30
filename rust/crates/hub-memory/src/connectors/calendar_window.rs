//! The instances of the calendars, which recording and the assistants read with rules of their own.

use std::sync::Arc;
use std::time::Duration;

use hub_js::{JsValue, iso_string, parse_date, stringify};
use hub_store::Param;
use tokio::sync::Mutex;
use url::Url;

use crate::cancel::Cancel;
use crate::connectors::google_auth::GoogleAuth;
use crate::connectors::http::{Login, Pages, ProviderHttp, Web, encode_component};
use crate::connectors::values::{filled, given, items};
use crate::data::{Data, js, string, to_text, truthy};
use crate::error::{Error, Result};
use crate::module::JobFailure;
use crate::sql::{jsons, write};
use crate::store::Store;

const DAY_MS: i64 = 86_400_000;
const QUARTER_MS: i64 = 15 * 60_000;
const MINUTE_MS: i64 = 60_000;
const PATIENCE: Duration = Duration::from_secs(10);

/// The first page address of the events of a calendar between `from` and `to`.
pub fn calendar_events(calendar: &str, from: &str, to: &str) -> Result<String> {
    let address = format!(
        "https://www.googleapis.com/calendar/v3/calendars/{}/events",
        encode_component(calendar)
    );
    let mut url = Url::parse(&address).map_err(|_| hub_contracts::ContractError::internal())?;
    url.query_pairs_mut()
        .append_pair("singleEvents", "true")
        .append_pair("orderBy", "startTime")
        .append_pair("maxResults", "250")
        .append_pair("timeMin", from)
        .append_pair("timeMax", to);
    Ok(url.into())
}

fn declined(attendee: &JsValue) -> bool {
    truthy(attendee.get("self"))
        && string(attendee.get("responseStatus")).as_deref() == Some("declined")
}

/// Whether an event takes the time of the person.
pub fn occupies_calendar(event: &JsValue) -> bool {
    let is = |name: &str, value: &str| string(event.get(name)).as_deref() == Some(value);
    !is("status", "cancelled")
        && !is("transparency", "transparent")
        && !is("eventType", "birthday")
        && !is("eventType", "workingLocation")
        && !truthy(event.get("start").and_then(|start| start.get("date")))
        && !items(event.get("attendees")).iter().any(declined)
}

/// Whether an event of `calendar` is one the person takes part in.
pub fn personal_calendar(calendar: &str, event: &JsValue, account: Option<&str>) -> bool {
    let own = |value: &JsValue| truthy(value.get("self"));
    calendar == "primary"
        || account == Some(calendar)
        || event.get("organizer").is_some_and(own)
        || items(event.get("attendees")).iter().any(own)
}

#[derive(Clone, Debug, Default)]
pub struct CalendarWindow {
    /// `{key, title, start, end, mine, projects}`.
    pub slots: Vec<JsValue>,
    /// The calendars whose slots can be trusted, as `[connector, calendar]` in JSON.
    pub calendars: Vec<String>,
    /// Some calendar could not be read and what is kept of it is old.
    pub unverified: bool,
}

/// One source whose calendars are read.
struct Account {
    id: String,
    config: JsValue,
    projects: JsValue,
}

/// One read per calendar per minute, shared by whoever asks at once.
pub struct CalendarAvailability {
    store: Store,
    google: Arc<GoogleAuth>,
    web: Arc<dyn Web>,
    cached: Mutex<Option<(i64, CalendarWindow)>>,
}

impl CalendarAvailability {
    pub fn new(store: Store, google: Arc<GoogleAuth>, web: Arc<dyn Web>) -> Self {
        Self {
            store,
            google,
            web,
            cached: Mutex::default(),
        }
    }

    /// The day before and the day after `now`, in Unix milliseconds.
    pub async fn read(&self, now: i64) -> Result<CalendarWindow> {
        let mut cached = self.cached.lock().await;
        if let Some((at, window)) = cached.as_ref()
            && now >= *at
            && now - at < MINUTE_MS
        {
            return Ok(window.clone());
        }
        let window = self.fetch(now).await?;
        *cached = Some((now, window.clone()));
        Ok(window)
    }

    async fn fetch(&self, now: i64) -> Result<CalendarWindow> {
        let (handle, cancel) = Cancel::pair();
        let deadline = tokio::spawn(async move {
            tokio::time::sleep(PATIENCE).await;
            handle.cancel();
        });
        let http = ProviderHttp::new(self.web.clone(), cancel);
        let query = "SELECT id,config,project_ids FROM connectors WHERE provider='google' AND \
                     enabled=1 AND coalesce(config->>'calendar_enabled',1)<>0";
        let rows = self.store.read(move |sql| jsons(&sql.query(query, &[])?));
        let rows = items(Some(&rows.await?));
        let outside = || Error::from(hub_contracts::ContractError::internal());
        let from = iso_string(now - DAY_MS).ok_or_else(outside)?;
        let to = iso_string(now + DAY_MS).ok_or_else(outside)?;
        let mut window = CalendarWindow::default();
        for row in rows {
            let column = |name: &str| row.get(name).cloned().unwrap_or(JsValue::Null);
            let account = Account {
                id: to_text(&column("id")),
                config: column("config"),
                projects: column("project_ids"),
            };
            let token = self.google.token(&account.id, None).await.is_ok();
            let configured = items(account.config.get("calendars"));
            let calendars = match configured.is_empty() {
                true => vec![js("primary")],
                false => configured,
            };
            for calendar in calendars.iter().map(to_text) {
                let slots = match token {
                    true => self.slots(&http, &account, &calendar, &from, &to).await,
                    false => Err(JobFailure::default()),
                };
                self.note(&mut window, &account.id, &calendar, slots.ok(), now)
                    .await?;
            }
        }
        deadline.abort();
        Ok(window)
    }

    async fn slots(
        &self,
        http: &ProviderHttp,
        account: &Account,
        calendar: &str,
        from: &str,
        to: &str,
    ) -> std::result::Result<Vec<JsValue>, JobFailure> {
        let token = self.google.token(&account.id, None).await?;
        let headers = [("Authorization", format!("Bearer {}", token.expose()))];
        let url = calendar_events(calendar, from, to)?;
        let mut pages = Pages::new(http, url, Login::Headers(&headers), "items");
        let mut slots = Vec::new();
        let email = string(account.config.get("email"));
        while let Some(events) = pages.next().await? {
            for event in events {
                let at = |name: &str| {
                    let moment = event.get(name).and_then(|moment| moment.get("dateTime"));
                    filled(moment).cloned()
                };
                let (Some(start), Some(end)) = (at("start"), at("end")) else {
                    continue;
                };
                if !occupies_calendar(&event) {
                    continue;
                }
                let id = event.get("id").cloned().unwrap_or(JsValue::Null);
                let key = JsValue::Array(vec![js(account.id.as_str()), js(calendar), id]);
                let title = filled(event.get("summary")).cloned();
                let mut slot = Data::default();
                slot.set("key", stringify(&key));
                slot.put("title".into(), title.unwrap_or_else(|| js("Reunión")));
                slot.put("start".into(), start);
                slot.put("end".into(), end);
                let mine = personal_calendar(calendar, &event, email.as_deref());
                slot.set("mine", mine);
                slot.put("projects".into(), account.projects.clone());
                slots.push(slot.into_value());
            }
        }
        Ok(slots)
    }

    /// Keeps what was read, or falls back on what was kept for up to a day.
    async fn note(
        &self,
        window: &mut CalendarWindow,
        connector: &str,
        calendar: &str,
        slots: Option<Vec<JsValue>>,
        now: i64,
    ) -> Result<()> {
        let key = stringify(&JsValue::Array(vec![js(connector), js(calendar)]));
        let (connector, calendar) = (connector.to_owned(), calendar.to_owned());
        if let Some(slots) = slots {
            let at = iso_string(now).unwrap_or_default();
            let kept = JsValue::Array(slots.clone());
            let query = "INSERT INTO calendar_availability_cache(connector_id,calendar,\
                         refreshed_at,slots) VALUES($1,$2,$3,$4) ON CONFLICT(connector_id,\
                         calendar) DO UPDATE SET refreshed_at=excluded.refreshed_at,\
                         slots=excluded.slots";
            write(&self.store.context.db, move |sql| {
                let params = [
                    connector.into(),
                    calendar.into(),
                    at.into(),
                    Param::Json(kept),
                ];
                sql.query(query, &params)?;
                Ok(())
            })
            .await?;
            window.calendars.push(key);
            window.slots.extend(slots);
            return Ok(());
        }
        let query = "SELECT refreshed_at,slots FROM calendar_availability_cache WHERE \
                     connector_id=$1 AND calendar=$2";
        let last = self
            .store
            .read(move |sql| jsons(&sql.query(query, &[connector.into(), calendar.into()])?))
            .await?;
        let last = items(Some(&last)).into_iter().next();
        let age = last.as_ref().map(|row| {
            let at = given(row.get("refreshed_at")).map(to_text);
            at.and_then(|at| parse_date(&at)).map(|at| now - at)
        });
        if let Some(row) = &last
            && let Some(Some(age)) = age
            && age < DAY_MS
        {
            window.slots.extend(items(row.get("slots")));
            if age <= QUARTER_MS {
                window.calendars.push(key);
            }
        }
        if !matches!(age, Some(Some(age)) if age <= QUARTER_MS) {
            window.unverified = true;
        }
        Ok(())
    }
}
