//! Calendar, Meet, Drive and Docs of a Google account.

use std::collections::{HashMap, HashSet};

use hub_contracts::ContractError;
use hub_contracts::memory::{IMPORT_INPUT, ImportInput, trimmed};
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::Param;
use url::Url;

use crate::connectors::google_auth::{GMAIL_SCOPE, GoogleBearer};
use crate::connectors::google_document::parse;
use crate::connectors::google_people::People;
use crate::connectors::http::{Failed, Login, Pages, encode_component};
use crate::connectors::jobs::Import;
use crate::connectors::values::{filled, given, items, or_null, present, shown};
use crate::data::{Data, js, object, string, to_text, truthy};
use crate::jobs::enqueue;
use crate::module::JobFailure;
use crate::projects::entities::link;
use crate::projects::sources::{self, resolve_participant};
use crate::sql::{jsons, write};

/// What a full sync reads of the calendars.
const WINDOW_DAYS: i64 = 90;
/// Meet keeps its records for about 30 days; late transcripts appear within them.
const MEET_DAYS: i64 = 29;
const DAY_MS: i64 = 86_400_000;
const DOCUMENT: &str = "application/vnd.google-apps.document";

fn enabled(config: &JsValue, name: &str) -> bool {
    config.get(name) != Some(&JsValue::Bool(false))
}

fn address(text: &str) -> Result<Url, JobFailure> {
    Url::parse(text).map_err(|_| ContractError::internal().into())
}

/// A refusal of access, which is not one of quota.
fn unreadable(failed: &Failed) -> bool {
    let error = failed.failure.error.as_ref();
    let limited = error.is_some_and(|error| error.transient);
    !limited && matches!(failed.status, Some(403 | 404))
}

/// What Meet says of one record.
#[derive(Default)]
struct Meeting {
    participants: Vec<JsValue>,
    /// Who speaks, by the name of the participant.
    speakers: HashMap<String, JsValue>,
    fragments: Vec<JsValue>,
    documents: Vec<JsValue>,
}

impl Import<'_> {
    pub(super) fn bearer(&self) -> GoogleBearer<'_> {
        GoogleBearer {
            google: self.google,
            connector: &self.connector.id,
        }
    }

    pub(super) fn at(&self, millis: i64) -> Result<String, JobFailure> {
        iso_string(millis).ok_or_else(|| ContractError::internal().into())
    }

    /// What every import of the source says of itself.
    pub(super) fn source(&self) -> Data {
        let mut input = Data::default();
        input.set("provider", "google");
        input.set("account", self.connector.id.as_str());
        input.set("connector_id", self.connector.id.as_str());
        input.put("project_ids".into(), self.connector.project_ids.clone());
        input
    }

    /// Imports and returns the ids of the source.
    pub(super) async fn keep(
        &self,
        input: Data,
        index_only: bool,
    ) -> Result<(String, String), JobFailure> {
        let input = input.into_value().to_serde();
        let imported = self
            .store
            .ingest(Some(&input), "connector:google", index_only)
            .await?;
        Ok((imported.entity_id, imported.version_id))
    }

    pub(super) async fn relate(
        &self,
        from: &str,
        to: &str,
        kind: &'static str,
    ) -> Result<(), JobFailure> {
        let input = object([("from_id", js(from)), ("to_id", js(to)), ("type", js(kind))]);
        let input = input.to_serde();
        self.store
            .change(move |sql| link(sql, Some(&input), "connector:google").map(drop))
            .await?;
        Ok(())
    }

    async fn queue_document(
        &self,
        document: &JsValue,
        related: (&'static str, &str),
        version: &str,
    ) -> Result<(), JobFailure> {
        let account = self.connector.id.as_str();
        let payload = object([
            ("connector_id", js(account)),
            ("document_id", document.clone()),
            (related.0, js(related.1)),
        ]);
        let key = format!("google-doc:{account}:{}:{version}", to_text(document));
        self.store
            .change(move |sql| enqueue(sql, "google_document", payload, &key).map(drop))
            .await?;
        Ok(())
    }

    pub(super) async fn google(&self) -> Result<(), JobFailure> {
        let mut people = People::default();
        let now = self.store.context.clock.now_ms();
        let since = self.at(now - WINDOW_DAYS * DAY_MS)?;
        let until = self.at(now)?;
        let config = &self.connector.config;
        let mut cursor = Data::new(Some(&self.connector.cursor));
        let mut imported = 0;
        if enabled(config, "calendar_enabled") {
            let window = Some(&mut cursor);
            self.calendar(&since, &until, window, &mut imported).await?;
        }
        if enabled(config, "meet_enabled") {
            self.meet(&mut people, &mut imported).await?;
        }
        let mut documents: Vec<JsValue> = Vec::new();
        let mut seen = HashSet::new();
        let mut add = |id: JsValue| {
            if seen.insert(to_text(&id)) {
                documents.push(id);
            }
        };
        items(config.get("document_ids"))
            .into_iter()
            .for_each(&mut add);
        let bearer = self.bearer();
        for folder in items(config.get("folder_ids")) {
            let folder = to_text(&folder).replace(['\'', '\\'], "");
            let mut url = address("https://www.googleapis.com/drive/v3/files")?;
            let query =
                format!("'{folder}' in parents and trashed=false and mimeType='{DOCUMENT}'");
            url.query_pairs_mut()
                .append_pair("q", &query)
                .append_pair("fields", "nextPageToken,files(id,name)")
                .append_pair("pageSize", "100");
            let mut pages = Pages::new(&self.http, url, Login::Bearer(&bearer), "files");
            while let Some(files) = pages.next().await? {
                for file in files {
                    add(file.get("id").cloned().unwrap_or(JsValue::Null));
                }
            }
        }
        for document in &documents {
            self.google_document(&to_text(document), None, None).await?;
        }
        let progress = object([
            ("stage", js("complete")),
            ("imported", js(imported)),
            ("documents", js(documents.len())),
        ]);
        self.run.progress(progress).await
    }

    /// Imports the events between `since` and `until`. A bounded window is read again on purpose:
    /// expanding recurring series without an end materializes decades of events, a sync token
    /// cannot carry one and it misses unchanged occurrences that enter a moving window. `cursor`
    /// notes each calendar whose last page was read.
    async fn calendar(
        &self,
        since: &str,
        until: &str,
        mut cursor: Option<&mut Data>,
        imported: &mut u32,
    ) -> Result<(), JobFailure> {
        let configured = items(self.connector.config.get("calendars"));
        let calendars = match configured.is_empty() {
            true => vec![js("primary")],
            false => configured,
        };
        let bearer = self.bearer();
        for calendar in calendars.iter().map(to_text) {
            if let (Some(since), Some(until)) = (parse_date(since), parse_date(until))
                && since >= until
            {
                continue;
            }
            let mut token = String::new();
            loop {
                self.run.check()?;
                let mut url = address(&format!(
                    "https://www.googleapis.com/calendar/v3/calendars/{}/events",
                    encode_component(&calendar)
                ))?;
                url.query_pairs_mut()
                    .append_pair("singleEvents", "true")
                    .append_pair("showDeleted", "true")
                    .append_pair("maxResults", "250")
                    .append_pair("timeMin", since)
                    .append_pair("timeMax", until);
                if !token.is_empty() {
                    url.query_pairs_mut().append_pair("pageToken", &token);
                }
                let login = Login::Bearer(&bearer);
                let page = self.http.request(url.as_str(), login, None).await?;
                for event in items(page.get("items")) {
                    self.run.check()?;
                    *imported += u32::from(self.event(&calendar, &event).await?);
                }
                let progress = object([
                    ("stage", js("calendar")),
                    ("calendar", js(calendar.as_str())),
                    ("imported", js(*imported)),
                ]);
                self.run.progress(progress).await?;
                token = given(page.get("nextPageToken"))
                    .map(to_text)
                    .unwrap_or_default();
                if token.is_empty() {
                    break;
                }
            }
            if let Some(cursor) = cursor.as_deref_mut() {
                cursor.remove(&format!("calendar:{calendar}"));
                let window = object([("from", js(since)), ("to", js(until))]);
                let key = format!("calendar_window:{calendar}");
                cursor.put(key.as_str().into(), window);
                let (id, saved) = (self.connector.id.clone(), cursor.value().clone());
                let query = "UPDATE connectors SET cursor=$2 WHERE id=$1";
                write(&self.store.context.db, move |sql| {
                    sql.query(query, &[id.into(), Param::Json(saved)])?;
                    Ok(())
                })
                .await?;
            }
        }
        Ok(())
    }

    /// Whether the event was imported: a cancelled one is only marked.
    async fn event(&self, calendar: &str, event: &JsValue) -> Result<bool, JobFailure> {
        let external = format!("calendar:{calendar}:{}", shown(event.get("id")));
        if string(event.get("status")).as_deref() == Some("cancelled") {
            // A cancelled event never deletes a conference or its transcript.
            let account = self.connector.id.clone();
            let query = "UPDATE entities SET data=jsonb_merge(data,'{\"status\":\"cancelled\"}'),\
                         updated_at=now() WHERE id IN(SELECT entity_id FROM sources WHERE \
                         provider='google' AND account=$1 AND external_id=$2)";
            write(&self.store.context.db, move |sql| {
                sql.query(query, &[account.into(), external.into()])?;
                Ok(())
            })
            .await?;
            return Ok(false);
        }
        let attendees = items(event.get("attendees"));
        let mut lines: Vec<String> = [event.get("summary"), event.get("description")]
            .into_iter()
            .filter_map(filled)
            .map(to_text)
            .collect();
        for attendee in &attendees {
            let of = |name: &str| given(attendee.get(name)).map(to_text);
            lines.push(format!(
                "{} {} ({})",
                of("displayName").unwrap_or_default(),
                of("email").unwrap_or_default(),
                of("responseStatus").unwrap_or_else(|| "needsAction".to_owned()),
            ));
        }
        let start = event.get("start");
        let attachments = given(event.get("attachments")).cloned();
        let attachments = attachments.unwrap_or(JsValue::Array(Vec::new()));
        let or =
            |name: &str, other: &str| given(event.get(name)).cloned().unwrap_or_else(|| js(other));
        let metadata = present([
            ("event_id", event.get("id").cloned()),
            ("calendar", Some(js(calendar))),
            ("status", event.get("status").cloned()),
            ("scheduled_start", Some(or_null(start))),
            ("scheduled_end", Some(or_null(event.get("end")))),
            ("transparency", Some(or("transparency", "opaque"))),
            ("eventType", Some(or("eventType", "default"))),
            ("organizer", Some(or_null(event.get("organizer")))),
            ("attendees", Some(JsValue::Array(attendees.clone()))),
            (
                "recurrence_id",
                Some(or_null(event.get("recurringEventId"))),
            ),
            (
                "original_start",
                Some(or_null(event.get("originalStartTime"))),
            ),
            ("meet_url", Some(or_null(event.get("hangoutLink")))),
            (
                "conference_data",
                Some(or_null(event.get("conferenceData"))),
            ),
            ("attachments", Some(attachments.clone())),
        ]);
        let mut input = self.source();
        input.set("external_id", external);
        input.set("kind", "event");
        let title = filled(event.get("summary")).cloned();
        input.put(
            "title".into(),
            title.unwrap_or_else(|| js("Reunión sin título")),
        );
        if let Some(url) = filled(event.get("htmlLink")) {
            input.put("url".into(), url.clone());
        }
        let occurred = start.and_then(|start| start.get("dateTime"));
        if let Some(occurred) = filled(occurred) {
            input.put("occurred_at".into(), occurred.clone());
        }
        input.set("text", lines.join("\n"));
        input.put("metadata".into(), metadata);
        input.put("original".into(), event.clone());
        let (entity, _) = self.keep(input, false).await?;
        // An attached document reaches a transcript after the records of Meet expired.
        for attachment in items(Some(&attachments)) {
            let mime = string(attachment.get("mimeType"));
            if let Some(file) = filled(attachment.get("fileId"))
                && mime.as_deref() == Some(DOCUMENT)
            {
                let updated = given(event.get("updated")).map(to_text).unwrap_or_default();
                self.queue_document(file, ("event_entity_id", &entity), &updated)
                    .await?;
            }
        }
        Ok(true)
    }

    async fn meet(&self, people: &mut People, imported: &mut u32) -> Result<(), JobFailure> {
        let now = self.store.context.clock.now_ms();
        let from = self.at(now - MEET_DAYS * DAY_MS)?;
        let mut url = address("https://meet.googleapis.com/v2/conferenceRecords")?;
        url.query_pairs_mut()
            .append_pair("filter", &format!("start_time >= \"{from}\""))
            .append_pair("pageSize", "100");
        let bearer = self.bearer();
        let login = Login::Bearer(&bearer);
        let mut pages = Pages::new(&self.http, url, login, "conferenceRecords");
        while let Some(conferences) = pages.next().await? {
            for conference in conferences {
                self.run.check()?;
                if self.conference(people, &conference).await? {
                    *imported += 1;
                    let progress = object([("stage", js("meet")), ("imported", js(*imported))]);
                    self.run.progress(progress).await?;
                }
            }
        }
        Ok(())
    }

    async fn record(&self, name: &str) -> Result<Meeting, JobFailure> {
        let bearer = self.bearer();
        let login = Login::Bearer(&bearer);
        let listing = |path: &str| format!("https://meet.googleapis.com/v2/{path}");
        let mut meeting = Meeting::default();
        let mut known = HashSet::new();
        let url = listing(&format!("{name}/participants?pageSize=250"));
        let mut pages = Pages::new(&self.http, url, login, "participants");
        while let Some(participants) = pages.next().await? {
            for participant in participants {
                let user = |kind: &str| participant.get(kind);
                let signed = |field: &str| user("signedinUser").and_then(|user| user.get(field));
                let id = given(signed("user")).or_else(|| participant.get("name"));
                let id = id.cloned();
                if let (Some(own), Some(id)) = (participant.get("name"), &id) {
                    meeting.speakers.insert(to_text(own), id.clone());
                }
                if !known.insert(shown(id.as_ref())) {
                    continue;
                }
                let display =
                    |kind: &str| given(user(kind).and_then(|user| user.get("displayName")));
                let display = display("signedinUser")
                    .or_else(|| display("anonymousUser"))
                    .or_else(|| display("phoneUser"));
                let display = display.cloned().unwrap_or_else(|| js("Sin identificar"));
                meeting.participants.push(present([
                    ("external_id", id),
                    ("name", Some(display)),
                    ("identity_verified", Some(js(truthy(signed("user"))))),
                ]));
            }
        }
        let url = listing(&format!("{name}/transcripts?pageSize=100"));
        let mut pages = Pages::new(&self.http, url, login, "transcripts");
        while let Some(transcripts) = pages.next().await? {
            for transcript in transcripts {
                if string(transcript.get("state")).as_deref() != Some("FILE_GENERATED") {
                    continue;
                }
                let destination = transcript.get("docsDestination");
                let document = destination.and_then(|to| to.get("document"));
                if let Some(document) = filled(document) {
                    meeting.documents.push(document.clone());
                }
                let entries = format!("{}/entries?pageSize=100", shown(transcript.get("name")));
                let mut pages =
                    Pages::new(&self.http, listing(&entries), login, "transcriptEntries");
                while let Some(entries) = pages.next().await? {
                    for entry in entries {
                        let text = given(entry.get("text")).map(to_text).unwrap_or_default();
                        if trimmed(&text).is_empty() {
                            continue;
                        }
                        let who = entry.get("participant");
                        let speaker = who.and_then(|who| meeting.speakers.get(&to_text(who)));
                        let speaker = given(speaker).or(who).cloned();
                        let metadata = present([
                            ("language", Some(or_null(entry.get("languageCode")))),
                            ("transcript", transcript.get("name").cloned()),
                        ]);
                        meeting.fragments.push(present([
                            ("text", Some(js(text))),
                            ("external_id", entry.get("name").cloned()),
                            ("speaker", speaker),
                            ("start_time", filled(entry.get("startTime")).cloned()),
                            ("end_time", filled(entry.get("endTime")).cloned()),
                            ("metadata", Some(metadata)),
                        ]));
                    }
                }
            }
        }
        Ok(meeting)
    }

    /// Whether the record had a transcript to import.
    async fn conference(
        &self,
        people: &mut People,
        conference: &JsValue,
    ) -> Result<bool, JobFailure> {
        let mut meeting = self.record(&shown(conference.get("name"))).await?;
        if meeting.fragments.is_empty() {
            return Ok(false);
        }
        let started = |fragment: &JsValue| {
            given(fragment.get("start_time"))
                .map(to_text)
                .unwrap_or_default()
        };
        meeting
            .fragments
            .sort_by(|a, b| hub_js::locale_compare(&started(a), &started(b)));
        let mut code = js("");
        if let Some(space @ JsValue::String(_)) = conference.get("space") {
            let url = format!("https://meet.googleapis.com/v2/{}", to_text(space));
            let bearer = self.bearer();
            match self.http.exchange(&url, Login::Bearer(&bearer), None).await {
                Ok(space) => {
                    code = given(space.get("meetingCode")).cloned().unwrap_or(code);
                }
                Err(failed) if unreadable(&failed) => {}
                Err(failed) => return Err(failed.failure),
            }
        }
        let account = self.connector.id.clone();
        let params = [
            Param::from(account.as_str()),
            to_text(&code).into(),
            conference
                .get("startTime")
                .map_or(Param::Null, |start| to_text(start).into()),
        ];
        let query = "SELECT e.* FROM entities e JOIN sources s ON s.entity_id=e.id WHERE \
                     s.account=$1 AND e.kind='event' AND \
                     e.data->'conference_data'->>'conferenceId'=$2 AND \
                     abs(unixepoch(e.data->'scheduled_start'->>'dateTime','subsec')-\
                     unixepoch($3,'subsec'))<21600";
        let matched = self
            .store
            .read(move |sql| jsons(&sql.query(query, &params)?))
            .await?;
        let matched = items(Some(&matched));
        let event = match matched.as_slice() {
            [only] => Some(only),
            _ => None,
        };
        let data = event.and_then(|event| event.get("data"));
        let attendees: Vec<String> = items(data.and_then(|data| data.get("attendees")))
            .iter()
            .filter_map(|attendee| filled(attendee.get("email")).map(to_text))
            .collect();
        let mut participants = Vec::with_capacity(meeting.participants.len());
        for person in meeting.participants {
            participants.push(self.resolve_person(people, person, &attendees).await?);
        }
        let start = conference.get("startTime");
        let title = given(event.and_then(|event| event.get("title"))).cloned();
        let title = title.unwrap_or_else(|| {
            js(format!(
                "Reunión {}",
                given(start).map(to_text).unwrap_or_default()
            ))
        });
        let documents = JsValue::Array(meeting.documents.clone());
        let found = match (event, matched.is_empty()) {
            (Some(_), _) => "matched",
            (None, false) => "ambiguous",
            (None, true) => "unresolved",
        };
        let metadata = present([
            ("conference", conference.get("name").cloned()),
            ("space", Some(or_null(conference.get("space")))),
            ("ended_at", Some(or_null(conference.get("endTime")))),
            ("document_ids", Some(documents)),
            ("calendar_match", Some(js(found))),
        ]);
        let fragments = JsValue::Array(meeting.fragments);
        let participants = JsValue::Array(participants);
        let original = object([
            ("conference", conference.clone()),
            ("fragments", fragments.clone()),
            ("participants", participants.clone()),
        ]);
        let mut input = self.source();
        if let Some(name) = conference.get("name") {
            input.put("external_id".into(), name.clone());
        }
        input.set("kind", "meeting");
        input.put("title".into(), title);
        if let Some(start) = start {
            input.put("occurred_at".into(), start.clone());
        }
        input.put("fragments".into(), fragments);
        input.put("participants".into(), participants);
        input.put("metadata".into(), metadata);
        input.put("original".into(), original);
        let (entity, version) = self.keep(input, false).await?;
        if let Some(event) = event {
            self.relate(&entity, &shown(event.get("id")), "calendar_event")
                .await?;
        }
        for document in &meeting.documents {
            self.queue_document(document, ("meeting_entity_id", &entity), &version)
                .await?;
        }
        Ok(true)
    }

    /// Imports an older period on request: the events of the calendars and the mail. Meet and
    /// Drive stay with the regular sync, and the cursors are not moved.
    pub(super) async fn google_range(&self, since: &str, until: &str) -> Result<(), JobFailure> {
        let mut imported = 0;
        if enabled(&self.connector.config, "calendar_enabled") {
            self.calendar(since, until, None, &mut imported).await?;
        }
        let mut mail = 0;
        if enabled(&self.connector.config, "gmail_enabled") {
            if self.google.granted(&self.connector.id, GMAIL_SCOPE)? {
                mail = self.gmail_range(since, until).await?;
            } else {
                let warning =
                    "La cuenta no autorizó la lectura de Gmail; el período se importó sin correos";
                self.run
                    .progress(object([("gmail_warning", js(warning))]))
                    .await?;
            }
        }
        let range = object([("since", js(since)), ("until", js(until))]);
        let progress = object([
            ("stage", js("complete")),
            ("imported", js(imported)),
            ("gmail_imported", js(mail)),
            ("range", range),
        ]);
        self.run.progress(progress).await
    }

    /// Imports a document, or parses again the copy kept of it. `related` is the meeting or the
    /// event it was found in.
    pub(super) async fn google_document(
        &self,
        id: &str,
        related: Option<&str>,
        kept: Option<JsValue>,
    ) -> Result<(), JobFailure> {
        let account = self.connector.id.clone();
        let external = format!("docs:{id}");
        let repeated = kept.as_ref().is_some_and(|kept| truthy(Some(kept)));
        let document = match kept.filter(|_| repeated) {
            Some(kept) => kept,
            None => {
                let url = format!(
                    "https://docs.googleapis.com/v1/documents/{}?includeTabsContent=true",
                    encode_component(id)
                );
                let bearer = self.bearer();
                match self.http.exchange(&url, Login::Bearer(&bearer), None).await {
                    Ok(document) => document,
                    Err(failed) if unreadable(&failed) => {
                        let query = "UPDATE sources SET status='inaccessible' WHERE \
                                     provider='google' AND account=$1 AND external_id=$2";
                        write(&self.store.context.db, move |sql| {
                            sql.query(query, &[account.into(), external.into()])?;
                            Ok(())
                        })
                        .await?;
                        let warning =
                            "Documento sin acceso; se conserva la copia anterior si existe";
                        let progress = object([
                            ("inaccessible_document", js(id)),
                            ("document_error", js(warning)),
                        ]);
                        return self.run.progress(progress).await;
                    }
                    Err(failed) => return Err(failed.failure),
                }
            }
        };
        // Speakers are only resolved within the meetings tied to the document or to its event.
        let params = [
            related.map_or(Param::Null, Param::from),
            id.into(),
            account.as_str().into(),
            external.as_str().into(),
        ];
        let query = "SELECT DISTINCT m.id,m.data FROM entities m WHERE m.kind='meeting' AND (\
                     m.id=$1 OR EXISTS(SELECT 1 FROM json_each(m.data,'$.document_ids') WHERE \
                     value=$2) OR EXISTS(SELECT 1 FROM links l WHERE l.from_id=m.id AND \
                     l.to_id=$1 AND l.type='calendar_event') OR EXISTS(SELECT 1 FROM links l JOIN \
                     sources s ON s.entity_id=l.from_id WHERE l.to_id=m.id AND \
                     l.type='meeting_document' AND s.account=$3 AND s.external_id=$4))";
        let meetings = self
            .store
            .read(move |sql| jsons(&sql.query(query, &params)?))
            .await?;
        let meetings = items(Some(&meetings));
        let mut roster = Vec::new();
        if !meetings.is_empty() {
            let ids: Vec<String> = meetings.iter().map(|m| shown(m.get("id"))).collect();
            let account = account.clone();
            let query = "SELECT DISTINCT p.id AS person_id,p.title AS name,i.external_id,\
                         i.verified AS identity_verified,p.data->>'email' AS email,\
                         p.data->>'email_status' AS email_status,p.data->>'email_source' AS \
                         email_source FROM links l JOIN entities p ON p.id=l.to_id JOIN \
                         identities i ON i.person_id=p.id WHERE l.from_id IN (SELECT value FROM \
                         json_each($1)) AND l.type='participant' AND i.provider='google' AND \
                         i.account=$2";
            let rows = self
                .store
                .read(move |sql| {
                    let params = [crate::data::list(&ids), account.into()];
                    jsons(&sql.query(query, &params)?)
                })
                .await?;
            for row in items(Some(&rows)) {
                if let JsValue::Object(entries) = row {
                    let known = entries.into_iter();
                    let known = known.filter(|(_, value)| *value != JsValue::Null);
                    roster.push(JsValue::Object(known.collect()));
                }
            }
        }
        let parsed = parse(&document, id, &roster);
        if parsed.fragments.is_empty() {
            return Ok(());
        }
        let title = filled(document.get("title")).cloned();
        let mut input = self.source();
        input.set("external_id", external.as_str());
        input.put(
            "title".into(),
            title.unwrap_or_else(|| js("Documento de Google")),
        );
        input.set("kind", "document");
        let url = format!(
            "https://docs.google.com/document/d/{}/edit",
            encode_component(id)
        );
        input.set("url", url);
        input.put("fragments".into(), JsValue::Array(parsed.fragments));
        input.put("participants".into(), JsValue::Array(parsed.participants));
        if let [meeting] = meetings.as_slice() {
            let data = meeting.get("data");
            if let Some(at) = filled(data.and_then(|data| data.get("occurred_at"))) {
                input.put("occurred_at".into(), at.clone());
            }
        }
        let mut metadata = Data::default();
        metadata.put("revision_id".into(), or_null(document.get("revisionId")));
        metadata.set("speaker_lines", parsed.speaker_lines);
        metadata.set("parser_version", 2);
        input.put("metadata".into(), metadata.into_value());
        input.put("original".into(), document);
        let (entity, _) = self.keep(input, repeated).await?;
        if let Some(related) = related.filter(|related| !related.is_empty()) {
            self.relate(&entity, related, "meeting_document").await?;
        }
        for meeting in &meetings {
            let meeting = shown(meeting.get("id"));
            self.relate(&entity, &meeting, "meeting_document").await?;
        }
        Ok(())
    }

    /// Repairs what is kept too: the retention of Meet must not limit it.
    pub(super) async fn google_repair(&self) -> Result<(), JobFailure> {
        let mut people = People::default();
        let account = self.connector.id.clone();
        let query = "SELECT external_id,display_name AS name,verified AS identity_verified FROM \
                     identities WHERE provider='google' AND account=$1 AND external_id LIKE \
                     'users/%'";
        let wanted = account.clone();
        let identities = self
            .store
            .read(move |sql| jsons(&sql.query(query, &[wanted.into()])?))
            .await?;
        let identities = items(Some(&identities));
        let progress = object([
            ("stage", js("identities")),
            ("identities_total", js(identities.len())),
            ("identities_completed", js(0)),
        ]);
        self.run.progress(progress).await?;
        let mut resolved = 0;
        for (index, row) in identities.into_iter().enumerate() {
            self.run.check()?;
            let person = self.resolve_person(&mut people, row, &[]).await?;
            resolved += u32::from(truthy(person.get("email")));
            self.refresh(person).await?;
            let progress = object([
                ("identities_completed", js(index + 1)),
                ("emails_resolved", js(resolved)),
            ]);
            self.run.progress(progress).await?;
        }
        let query = "SELECT external_id,current_version_id FROM sources WHERE provider='google' \
                     AND account=$1 AND external_id LIKE 'docs:%'";
        let documents = self
            .store
            .read(move |sql| jsons(&sql.query(query, &[account.into()])?))
            .await?;
        let documents = items(Some(&documents));
        let progress = object([
            ("stage", js("document_speakers")),
            ("documents_total", js(documents.len())),
            ("documents_completed", js(0)),
        ]);
        self.run.progress(progress).await?;
        for (index, source) in documents.iter().enumerate() {
            self.run.check()?;
            let version = shown(source.get("current_version_id"));
            let directory = self.store.context.directory.clone();
            let original = self
                .store
                .read(move |sql| sources::original(sql, &directory, &version))
                .await?;
            let external = shown(source.get("external_id"));
            let id = external.strip_prefix("docs:").unwrap_or_default();
            let kept = original.get("original").cloned();
            self.google_document(id, None, kept).await?;
            let progress = object([("documents_completed", js(index + 1))]);
            self.run.progress(progress).await?;
        }
        self.run.progress(object([("stage", js("complete"))])).await
    }

    /// Writes again who a participant of the source is.
    async fn refresh(&self, person: JsValue) -> Result<(), JobFailure> {
        // An import of one empty document is what carries the source to the profile.
        let mut input = self.source();
        input.set("external_id", "refresh");
        input.set("kind", "document");
        input.set("title", "refresh");
        input.set("text", "refresh");
        input.put("participants".into(), JsValue::Array(vec![person]));
        let input = input.into_value().to_serde();
        let input = IMPORT_INPUT
            .parse(Some(&input))
            .map_err(crate::error::Error::from)?;
        let input: ImportInput =
            serde_json::from_value(input).map_err(|_| ContractError::internal())?;
        write(&self.store.context.db, move |sql| {
            for person in &input.participants {
                resolve_participant(sql, &input, person)?;
            }
            Ok(())
        })
        .await?;
        Ok(())
    }
}
