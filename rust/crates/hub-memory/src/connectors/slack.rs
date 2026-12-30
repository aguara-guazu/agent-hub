//! Import of the threads of the chosen Slack channels.

use std::collections::{HashMap, HashSet};

use hub_contracts::ContractError;
use hub_contracts::memory::trimmed;
use hub_js::{JsValue, iso_string, parse_date};
use url::form_urlencoded::Serializer;

use crate::connectors::jobs::Import;
use crate::data::{Data, head, js, object, string, to_text, truthy};
use crate::decisions::exclusions::is_excluded_any;
use crate::module::JobFailure;
use crate::sql::write;

const COVERAGE: &str = "Canales elegidos; historial reciente y todos los hilos ya importados";
const KNOWN: [&str; 5] = [
    "missing_scope",
    "not_in_channel",
    "invalid_auth",
    "token_revoked",
    "channel_not_found",
];
const DAY: f64 = 86_400.0;

fn array(value: Option<&JsValue>) -> Vec<JsValue> {
    match value {
        Some(JsValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn filled(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|value| truthy(Some(value)))
}

fn given(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|value| **value != JsValue::Null)
}

/// `Number(value)` of a text or a number.
fn number(value: &JsValue) -> f64 {
    match value {
        JsValue::Number(number) => *number,
        value => {
            let text = to_text(value);
            match trimmed(&text) {
                "" => 0.0,
                text => text.parse().unwrap_or(f64::NAN),
            }
        }
    }
}

fn cursor_of(page: &JsValue) -> String {
    let metadata = page.get("response_metadata");
    let cursor = metadata.and_then(|metadata| metadata.get("next_cursor"));
    given(cursor).map(to_text).unwrap_or_default()
}

/// Messages by their `ts`, in the order they arrived. A second one replaces the first in place.
#[derive(Default)]
struct Messages {
    rows: Vec<(String, JsValue)>,
    places: HashMap<String, usize>,
}

impl Messages {
    fn set(&mut self, ts: String, message: JsValue) {
        match self
            .places
            .get(&ts)
            .and_then(|place| self.rows.get_mut(*place))
        {
            Some(row) => row.1 = message,
            None => {
                self.places.insert(ts.clone(), self.rows.len());
                self.rows.push((ts, message));
            }
        }
    }

    fn take(&mut self, page: &JsValue) {
        for message in array(page.get("messages")) {
            if let Some(ts) = filled(message.get("ts")).map(to_text) {
                self.set(ts, message);
            }
        }
    }
}

/// What one run learns about the account.
#[derive(Default)]
struct Session {
    token: String,
    /// The user of the token, once a direct message asked for it.
    own: Option<String>,
    users: HashMap<String, JsValue>,
}

impl Import<'_> {
    async fn call(
        &self,
        token: &str,
        method: &str,
        params: &[(&str, &str)],
    ) -> Result<JsValue, JobFailure> {
        // The serializer is not `Send`: it ends before the request.
        let query = Serializer::new(String::new()).extend_pairs(params).finish();
        let url = format!("https://slack.com/api/{method}?{query}");
        let headers = [("Authorization", format!("Bearer {token}"))];
        let result = self.http.json(&url, &headers, None).await?;
        if truthy(result.get("ok")) {
            return Ok(result);
        }
        let reason = string(result.get("error")).unwrap_or_default();
        if reason == "thread_not_found" {
            return Err(ContractError::new(404, "El hilo ya no está disponible").into());
        }
        let reason = match KNOWN.contains(&reason.as_str()) {
            true => reason.as_str(),
            false => "revisá permisos y límites de la cuenta",
        };
        let message = format!("Slack no pudo leer {method}: {reason}");
        Err(ContractError::new(409, message).into())
    }

    /// The direct message of the person with themselves carries the decision requests: it is never
    /// read, even without its tombstone.
    async fn is_own_message(
        &self,
        session: &mut Session,
        channel: &str,
    ) -> Result<bool, JobFailure> {
        if !channel.starts_with('D') {
            return Ok(false);
        }
        if session.own.is_none() {
            let answer = self.call(&session.token, "auth.test", &[]).await?;
            let user = given(answer.get("user_id")).map(to_text);
            session.own = Some(user.unwrap_or_default());
        }
        let own = session.own.clone().unwrap_or_default();
        if own.is_empty() {
            let message = "Slack no identificó al usuario del token; no se puede descartar que este mensaje directo sea el de las solicitudes de decisión";
            return Err(ContractError::new(409, message).into());
        }
        let params = [("channel", channel)];
        let answer = self
            .call(&session.token, "conversations.info", &params)
            .await?;
        let info = answer.get("channel");
        let of = |name: &str| info.and_then(|info| info.get(name));
        Ok(of("is_im") == Some(&JsValue::Bool(true)) && of("user") == Some(&js(own)))
    }

    /// Who wrote; an account that cannot be read is named by its id.
    async fn participant(&self, session: &mut Session, id: &str) -> JsValue {
        if !session.users.contains_key(id) {
            let params = [("user", id)];
            let answer = self.call(&session.token, "users.info", &params).await;
            let user = answer.ok();
            let user = user.and_then(|answer| given(answer.get("user")).cloned());
            let user = user.unwrap_or(JsValue::Object(Vec::new()));
            session.users.insert(id.to_owned(), user);
        }
        let user = session.users.get(id);
        let of = |name: &str| user.and_then(|user| user.get(name));
        let profile = |name: &str| of("profile").and_then(|profile| profile.get(name));
        let name = given(profile("real_name"))
            .or_else(|| given(of("real_name")))
            .or_else(|| given(of("name")))
            .cloned();
        let mut participant = Data::default();
        participant.set("external_id", id);
        participant.put("name".into(), name.unwrap_or_else(|| js(id)));
        if let Some(email) = filled(profile("email")) {
            participant.put("email".into(), email.clone());
        }
        participant.set("identity_verified", truthy(of("id")));
        participant.into_value()
    }

    pub(super) async fn slack(&self) -> Result<(), JobFailure> {
        let Some(token) = self.credential("token") else {
            let message =
                "Configurá un token de Slack con lectura de los canales e hilos seleccionados";
            return Err(ContractError::new(409, message).into());
        };
        let config = &self.connector.config;
        let channels = array(config.get("channel_ids"));
        if channels.is_empty() {
            let message = "Seleccioná al menos un canal de Slack";
            return Err(ContractError::new(409, message).into());
        }
        let mut session = Session {
            token,
            ..Session::default()
        };
        let mut cursor = Data::new(Some(&self.connector.cursor));
        let now = self.store.context.clock.now_ms() as f64 / 1000.0;
        let started = to_text(&JsValue::Number(now));
        let since = match filled(config.get("since")) {
            Some(since) => {
                parse_date(&to_text(since)).map_or(f64::NAN, |since| since as f64 / 1000.0)
            }
            None => now - 30.0 * DAY,
        };
        let mut imported = 0u32;
        for channel in channels.iter().map(to_text) {
            // A conversation of decision requests is not read at all.
            let wanted = channel.clone();
            let excluded = self
                .store
                .read(move |sql| is_excluded_any(sql, "slack", None, &[("conversation", &wanted)]));
            if excluded.await? || self.is_own_message(&mut session, &channel).await? {
                continue;
            }
            let read = given(cursor.get(&channel)).map_or(since, number);
            let read = read - 7.0 * DAY;
            // `Math.max` of a value that is not a number is not a number.
            let oldest = match since.is_nan() || read.is_nan() {
                true => f64::NAN,
                false => since.max(read),
            };
            let oldest = to_text(&JsValue::Number(oldest));
            let roots = self
                .roots(&session.token, &channel, &oldest, &started)
                .await?;
            for (ts, root) in roots.rows {
                self.run.check()?;
                if self.thread(&mut session, &channel, &ts, &root).await? {
                    imported += 1;
                    let progress = object([
                        ("imported", js(imported)),
                        ("channel", js(channel.as_str())),
                        ("coverage", js(COVERAGE)),
                    ]);
                    self.run.progress(progress).await?;
                }
            }
            cursor.set(&channel, started.as_str());
            let (id, saved) = (self.connector.id.clone(), cursor.value().clone());
            let query = "UPDATE connectors SET cursor=$2 WHERE id=$1";
            write(&self.store.context.db, move |sql| {
                sql.query(query, &[id.into(), hub_store::Param::Json(saved)])?;
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    /// Recent history discovers roots; every root imported before is visited again, also one that
    /// had no replies.
    async fn roots(
        &self,
        token: &str,
        channel: &str,
        oldest: &str,
        latest: &str,
    ) -> Result<Messages, JobFailure> {
        let mut roots = Messages::default();
        let mut next = String::new();
        let mut seen = HashSet::new();
        loop {
            let mut params = vec![
                ("channel", channel),
                ("oldest", oldest),
                ("latest", latest),
                ("inclusive", "true"),
                ("limit", "100"),
            ];
            if !next.is_empty() {
                params.push(("cursor", &next));
            }
            let page = self.call(token, "conversations.history", &params).await?;
            roots.take(&page);
            next = cursor_of(&page);
            if next.is_empty() {
                break;
            }
            if !seen.insert(next.clone()) {
                return Err(ContractError::new(422, "Slack repitió un cursor").into());
            }
        }
        let (id, wanted) = (self.connector.id.clone(), channel.to_owned());
        let query = "SELECT e.data->>'thread_ts' AS ts FROM entities e JOIN sources s ON \
                     s.entity_id=e.id WHERE s.connector_id=$1 AND e.data->>'channel'=$2";
        let previous = self.store.read(move |sql| {
            let rows = sql.query(query, &[id.into(), wanted.into()])?;
            let ts = rows
                .iter()
                .filter_map(|row| row.text("ts").map(str::to_owned));
            Ok(ts.collect::<Vec<_>>())
        });
        for ts in previous.await? {
            if !ts.is_empty() && !roots.places.contains_key(&ts) {
                let root = object([("ts", js(ts.as_str())), ("reply_count", js(1))]);
                roots.set(ts, root);
            }
        }
        Ok(roots)
    }

    /// The messages of a thread; none when it is gone.
    async fn messages(
        &self,
        token: &str,
        channel: &str,
        ts: &str,
        root: &JsValue,
    ) -> Result<Messages, JobFailure> {
        let mut messages = Messages::default();
        if truthy(root.get("text")) {
            messages.set(ts.to_owned(), root.clone());
        }
        if !truthy(root.get("reply_count")) {
            return Ok(messages);
        }
        let mut next = String::new();
        let mut seen = HashSet::new();
        loop {
            let mut params = vec![("channel", channel), ("ts", ts), ("limit", "100")];
            if !next.is_empty() {
                params.push(("cursor", &next));
            }
            let page = match self.call(token, "conversations.replies", &params).await {
                Ok(page) => page,
                Err(failure) => {
                    let gone = failure
                        .error
                        .as_ref()
                        .is_some_and(|error| error.status == 404);
                    if !gone {
                        return Err(failure);
                    }
                    let account = self.connector.id.clone();
                    let thread = format!("{channel}:{ts}");
                    let query = "UPDATE sources SET status='inaccessible' WHERE \
                                 provider='slack' AND account=$1 AND external_id=$2";
                    write(&self.store.context.db, move |sql| {
                        sql.query(query, &[account.into(), thread.into()])?;
                        Ok(())
                    })
                    .await?;
                    return Ok(Messages::default());
                }
            };
            messages.take(&page);
            next = cursor_of(&page);
            if next.is_empty() {
                return Ok(messages);
            }
            if !seen.insert(next.clone()) {
                return Err(ContractError::new(422, "Slack repitió un cursor de hilo").into());
            }
        }
    }

    /// Whether the thread had something to import.
    async fn thread(
        &self,
        session: &mut Session,
        channel: &str,
        ts: &str,
        root: &JsValue,
    ) -> Result<bool, JobFailure> {
        let messages = self.messages(&session.token, channel, ts, root).await?;
        let count = messages.rows.len();
        let original: Vec<JsValue> = messages.rows.iter().map(|(_, row)| row.clone()).collect();
        let mut ordered = messages.rows;
        ordered.sort_by(|a, b| hub_js::locale_compare(&a.0, &b.0));
        let mut fragments = Vec::new();
        let mut participants = Vec::new();
        let mut known = HashSet::new();
        let mut title = None;
        for (ts_of, message) in &ordered {
            let text = string(message.get("text")).unwrap_or_default();
            if trimmed(&text).is_empty() {
                continue;
            }
            let speaker = given(message.get("user")).or_else(|| given(message.get("bot_id")));
            let speaker = filled(speaker).map(to_text);
            if let Some(speaker) = &speaker
                && known.insert(speaker.clone())
            {
                participants.push(self.participant(session, speaker).await);
            }
            let millis = number(&js(ts_of.as_str())) * 1000.0;
            let at = millis.is_finite().then_some(millis as i64);
            let at = at.and_then(iso_string).ok_or_else(|| JobFailure {
                diagnostic: Some("Invalid time value".to_owned()),
                ..JobFailure::default()
            })?;
            let edited = given(message.get("edited")).cloned();
            let metadata = object([
                ("channel", js(channel)),
                ("thread_ts", js(ts)),
                ("slack_ts", js(ts_of.as_str())),
                ("edited", edited.unwrap_or(JsValue::Null)),
            ]);
            title.get_or_insert_with(|| JsValue::String(head(&text, 150)));
            let mut fragment = Data::default();
            fragment.set("text", text.as_str());
            fragment.set("external_id", ts_of.as_str());
            if let Some(speaker) = &speaker {
                fragment.set("speaker", speaker.as_str());
            }
            fragment.set("start_time", at);
            fragment.put("metadata".into(), metadata);
            fragments.push(fragment.into_value());
        }
        let Some(title) = title else {
            return Ok(false);
        };
        let params = [("conversation_id", channel), ("message_ts", ts)];
        let link = self
            .call(&session.token, "chat.getPermalink", &params)
            .await?;
        let started = number(&js(ts)) * 1000.0;
        let occurred = started.is_finite().then_some(started as i64);
        let occurred = occurred.and_then(iso_string).ok_or_else(|| JobFailure {
            diagnostic: Some("Invalid time value".to_owned()),
            ..JobFailure::default()
        })?;
        let account = self.connector.id.as_str();
        let metadata = object([
            ("channel", js(channel)),
            ("thread_ts", js(ts)),
            ("has_replies", js(count > 1)),
        ]);
        let mut input = Data::default();
        input.set("provider", "slack");
        input.set("account", account);
        input.set("connector_id", account);
        input.set("external_id", format!("{channel}:{ts}"));
        input.set("kind", "message");
        input.put("title".into(), title);
        if let Some(url) = filled(link.get("permalink")) {
            input.put("url".into(), url.clone());
        }
        input.set("occurred_at", occurred);
        input.put("participants".into(), JsValue::Array(participants));
        input.put("fragments".into(), JsValue::Array(fragments));
        input.put("project_ids".into(), self.connector.project_ids.clone());
        input.put("metadata".into(), metadata);
        input.put("original".into(), JsValue::Array(original));
        self.ingest(input.into_value()).await?;
        Ok(true)
    }
}
