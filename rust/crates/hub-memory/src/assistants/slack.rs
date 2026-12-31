//! The threads of a watched Slack channel: what waits for the owner and how to answer.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_js::{JsValue, iso_string, stringify};
use hub_store::Secret;
use regress::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::form_urlencoded::Serializer;

use super::portfolio::{SlackAccount, Within, channel_within_project};
use super::signal::{Kind, Signal};
use super::trimmed;
use crate::cancel::Cancel;
use crate::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use crate::data::{Data, head, string, truthy};
use crate::decisions::exclusions::is_excluded_any;
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::store::Store;

const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(8);
const PAGE_LIMIT: usize = 100;
/// Refusals of a post that will repeat until the account or the channel changes.
const REJECTED: [&str; 8] = [
    "missing_scope",
    "not_authed",
    "invalid_auth",
    "token_revoked",
    "channel_not_found",
    "not_in_channel",
    "is_archived",
    "restricted_action",
];

fn refused(status: u16, message: impl Into<String>) -> Error {
    ContractError::new(status, message).into()
}

fn require(holds: bool, status: u16, message: &str) -> Result<()> {
    if holds {
        Ok(())
    } else {
        Err(refused(status, message))
    }
}

/// SHA-256 of the `JSON.stringify` form.
pub fn digest(value: &JsValue) -> String {
    let digest = Sha256::digest(stringify(value).as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A message timestamp: `seconds.fraction`.
fn is_stamp(text: &str) -> bool {
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    text.split_once('.').is_some_and(|(seconds, fraction)| {
        (9..=16).contains(&seconds.len())
            && (1..=6).contains(&fraction.len())
            && digits(seconds)
            && digits(fraction)
    })
}

/// The parsed watch of a profile.
#[derive(Clone, Debug)]
pub struct Watched {
    pub connector: String,
    pub channel: String,
    pub owner: String,
    pub team: String,
    pub colleagues: Vec<String>,
}

impl Watched {
    pub fn new(watch: &Value) -> Self {
        let text = |key: &str| watch[key].as_str().unwrap_or_default().to_owned();
        Self {
            connector: text("connector_id"),
            channel: text("channel"),
            owner: text("owner"),
            team: text("team"),
            colleagues: watch["colleagues"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c.as_str().map(str::to_owned))
                .collect(),
        }
    }

    fn colleague(&self, user: &str) -> bool {
        self.colleagues.iter().any(|c| c == user)
    }
}

#[derive(Clone, Debug)]
pub struct SlackRead {
    pub messages: Vec<JsValue>,
    pub fingerprint: String,
    pub handled: bool,
    pub signal: Option<Signal>,
}

fn field(message: &JsValue, key: &str) -> String {
    string(message.get(key)).unwrap_or_default()
}

fn stamp_of(message: &JsValue) -> f64 {
    field(message, "ts").parse().unwrap_or_default()
}

fn request(text: &str) -> bool {
    static PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::with_flags(
            r"[?¿]|\b(necesit|urgente|bloque|pendiente|revisi[oó]n|confirm|demo|reuni[oó]n|please|blocked|need|review|[A-Z]+-\d+)",
            "iu",
        )
        .ok()
    });
    PATTERN.as_ref().is_some_and(|p| p.find(text).is_some())
}

fn urgent(text: &str) -> bool {
    static PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::with_flags(
            r"\b(urgente|bloquead[oa]s?|ca[ií]d[oa]|incidente|outage|blocked)\b",
            "iu",
        )
        .ok()
    });
    PATTERN.as_ref().is_some_and(|p| p.find(text).is_some())
}

fn clipped(text: &str, units: usize) -> String {
    head(text, units).to_string_lossy()
}

/// `assistant` is the user of the bot that posts for the owner, when the connection is one.
pub fn inspect_thread(
    watch: &Watched,
    root: &str,
    messages: &[JsValue],
    assistant: Option<&str>,
) -> SlackRead {
    let mut ordered: Vec<JsValue> = messages
        .iter()
        .filter(|m| {
            let thread = field(m, "thread_ts");
            is_stamp(&field(m, "ts")) && (thread.is_empty() || thread == root)
        })
        .cloned()
        .collect();
    ordered.sort_by(|a, b| stamp_of(a).total_cmp(&stamp_of(b)));
    let from_assistant = |m: &JsValue| {
        assistant.is_some_and(|id| !id.is_empty() && field(m, "user") == id)
            && truthy(m.get("client_msg_id"))
    };
    let attended = |m: &JsValue| {
        let user = field(m, "user");
        user == watch.owner || watch.colleagues.contains(&user) || from_assistant(m)
    };
    let visible: Vec<&JsValue> = ordered
        .iter()
        .filter(|m| {
            let subtype = field(m, "subtype");
            truthy(m.get("user"))
                && (!truthy(m.get("bot_id")) || from_assistant(m))
                && !trimmed(&field(m, "text")).is_empty()
                && (subtype.is_empty() || subtype == "thread_broadcast" || from_assistant(m))
        })
        .collect();
    let said = |m: &&JsValue| {
        let part = |value: Option<&JsValue>| value.cloned().unwrap_or(JsValue::Null);
        let edited = m.get("edited").and_then(|e| e.get("ts"));
        JsValue::Array(vec![
            part(m.get("ts")),
            part(m.get("user")),
            part(m.get("text")),
            part(edited),
        ])
    };
    let fingerprint = digest(&JsValue::Array(visible.iter().map(said).collect()));
    let last = visible.last().copied();
    let handled = last.is_some_and(attended);
    let from = visible
        .iter()
        .rposition(|m| attended(m))
        .map_or(0, |at| at + 1);
    let pending = visible.get(from..).unwrap_or_default();
    let (Some(last), Some(&oldest), false) = (last, pending.first(), handled) else {
        return SlackRead {
            messages: ordered,
            fingerprint,
            handled,
            signal: None,
        };
    };
    let marker = format!("<@{}>", watch.owner);
    let first = pending
        .iter()
        .copied()
        .find(|m| {
            let text = field(m, "text");
            text.contains(&marker) || request(&text)
        })
        .unwrap_or(oldest);
    let text = if std::ptr::eq(first, last) {
        clipped(&field(last, "text"), 4000)
    } else {
        clipped(&field(first, "text"), 2000) + "\n" + &clipped(&field(last, "text"), 2000)
    };
    let mention = pending.iter().any(|m| field(m, "text").contains(&marker));
    let question = pending.iter().any(|m| request(&field(m, "text")));
    let pressing = pending.iter().any(|m| urgent(&field(m, "text")));
    let ts = field(last, "ts");
    let url = format!(
        "https://app.slack.com/archives/{}/p{}",
        watch.channel,
        ts.replacen('.', "", 1)
    );
    let mut reasons = vec![if mention {
        "Te mencionaron en el canal".to_owned()
    } else {
        "Conversación del canal del cliente".to_owned()
    }];
    if pressing {
        reasons.push("El mensaje indica un bloqueo o incidente".to_owned());
    }
    let score = 3 + u8::from(mention) * 3 + u8::from(question) + u8::from(pressing) * 3;
    let at = iso_string((stamp_of(first) * 1000.0).trunc() as i64).unwrap_or_default();
    let mut source = Data::default();
    for (key, value) in [
        ("root", json!(root)),
        ("ts", json!(ts)),
        ("channel", json!(watch.channel)),
        ("team", json!(watch.team)),
        ("connector_id", json!(watch.connector)),
        ("owner", json!(watch.owner)),
        ("mention", json!(mention)),
        ("question", json!(question)),
        ("url", json!(url)),
    ] {
        source.set(key, value);
    }
    let signal = Signal {
        key: ["slack", &watch.team, &watch.channel, root].join("/"),
        kind: Kind::Slack,
        title: clipped(&text, 180),
        text,
        at,
        url,
        score: f64::from(score.min(10)),
        reasons,
        fingerprint: fingerprint.clone(),
        source,
        evidence: None,
    };
    SlackRead {
        messages: ordered,
        fingerprint,
        handled,
        signal: Some(signal),
    }
}

/// A live view of one watched channel.
pub trait Channel: Send {
    /// Roots of the threads with messages after `since`, in Unix milliseconds.
    fn roots(&mut self, since: i64) -> Reply<'_, Vec<String>, Error>;
    fn thread<'a>(&'a mut self, ts: &'a str, refresh: bool) -> Reply<'a, SlackRead, Error>;
    /// Returns the timestamp of the posted reply.
    fn send<'a>(
        &'a mut self,
        ts: &'a str,
        text: &'a str,
        request: &'a str,
    ) -> Reply<'a, String, Error>;
}

type Gate = Arc<dyn Fn() -> bool + Send + Sync>;

/// The Slack accounts of the connections and the pauses Slack asked for.
pub struct Slack {
    store: Store,
    web: Arc<dyn Web>,
    cooldown: Mutex<HashMap<String, i64>>,
    identities: Mutex<HashMap<String, Known>>,
}

/// What the last `auth.test` of a connection said.
struct Known {
    credential: String,
    until: i64,
    value: Option<SlackAccount>,
}

impl Slack {
    pub fn new(store: Store, web: Arc<dyn Web>) -> Self {
        Self {
            store,
            web,
            cooldown: Mutex::default(),
            identities: Mutex::default(),
        }
    }

    /// The team and the person of a connection. A bot's own user is not evidence of who the local
    /// person is.
    pub async fn identity(&self, connector: &str) -> Result<Option<SlackAccount>> {
        let Some(token) = self.token(connector)? else {
            return Ok(None);
        };
        let credential = digest(&JsValue::String(token.expose().as_str().into()));
        let now = self.store.context.clock.now_ms();
        {
            let known = self.identities.lock();
            let known = known.unwrap_or_else(PoisonError::into_inner);
            let current = known.get(connector);
            if let Some(current) = current.filter(|k| k.credential == credential && k.until > now) {
                return Ok(current.value.clone());
            }
        }
        let request = WebRequest {
            method: "POST",
            url: "https://slack.com/api/auth.test".to_owned(),
            headers: vec![("Authorization", format!("Bearer {}", token.expose()))],
            body: None,
            timeout: READ_TIMEOUT,
        };
        let answer = send(self.web.as_ref(), request, &Cancel::never()).await?;
        let data = if answer.ok() {
            Some(answer.json().map_err(failed)?)
        } else {
            None
        };
        let value = data
            .filter(|d| truthy(d.get("ok")) && !truthy(d.get("bot_id")))
            .and_then(|d| {
                let text = |key: &str| string(d.get(key)).filter(|v| !v.is_empty());
                Some(SlackAccount {
                    team: text("team_id")?,
                    owner: text("user_id")?,
                })
            });
        let kept = if value.is_some() { 300_000 } else { 60_000 };
        let known = self.identities.lock();
        let mut known = known.unwrap_or_else(PoisonError::into_inner);
        let entry = Known {
            credential,
            until: now + kept,
            value: value.clone(),
        };
        known.insert(connector.to_owned(), entry);
        Ok(value)
    }

    fn token(&self, connector: &str) -> Result<Option<Secret<String>>> {
        let stored = self.store.context.vault.read(connector)?;
        let token = stored.and_then(|value| string(value.expose().get("token")));
        Ok(token.filter(|t| !t.is_empty()).map(Secret::new))
    }

    /// The name of a channel, `None` when the account cannot tell.
    pub async fn channel_name(
        &self,
        connector: &str,
        channel: &str,
        cancel: &Cancel,
    ) -> Result<Option<String>> {
        let Some(token) = self.token(connector)? else {
            return Ok(None);
        };
        let query = Serializer::new(String::new())
            .append_pair("channel", channel)
            .finish();
        let request = WebRequest {
            method: "GET",
            url: format!("https://slack.com/api/conversations.info?{query}"),
            headers: vec![("Authorization", format!("Bearer {}", token.expose()))],
            body: None,
            timeout: READ_TIMEOUT,
        };
        let answer = send(self.web.as_ref(), request, cancel).await?;
        if !answer.ok() {
            return Ok(None);
        }
        let data = answer.json().map_err(failed)?;
        let name = data.get("channel").and_then(|c| string(c.get("name")));
        Ok(name.filter(|_| truthy(data.get("ok"))))
    }

    /// The live connection is resolved again for every effect: a removed project, channel,
    /// credential or exclusion revokes delivery.
    pub async fn access(
        self: &Arc<Self>,
        project: &str,
        watch: Watched,
        enabled: Gate,
        cancel: Cancel,
    ) -> Result<Access> {
        let mut access = Access {
            slack: self.clone(),
            project: project.to_owned(),
            watch,
            enabled,
            cancel,
            credential: Secret::new(String::new()),
            identity: Identity::default(),
            recent: None,
            name: None,
        };
        access.credential = access.authorized().await?;
        let identity = access.api("auth.test", &[], false).await?;
        access.identity = Identity {
            user: string(identity.get("user_id")),
            bot: string(identity.get("bot_id")).filter(|b| !b.is_empty()),
        };
        let same_team = string(identity.get("team_id")).as_deref() == Some(&*access.watch.team);
        let owner = access.identity.user.as_deref() == Some(&*access.watch.owner);
        require(
            same_team && (access.identity.bot.is_some() || owner),
            409,
            "La identidad de Slack cambió",
        )?;
        Ok(access)
    }
}

fn failed(failure: crate::module::JobFailure) -> Error {
    match failure.error {
        Some(error) => Error::Refused(*error),
        None => refused(500, "fetch failed"),
    }
}

async fn send(web: &dyn Web, request: WebRequest, cancel: &Cancel) -> Result<WebAnswer> {
    let answer = cancel.or(web.send(request)).await;
    answer
        .ok_or_else(|| refused(500, "This operation was aborted"))?
        .map_err(failed)
}

#[derive(Clone, Debug, Default)]
struct Identity {
    user: Option<String>,
    bot: Option<String>,
}

pub struct Access {
    slack: Arc<Slack>,
    project: String,
    watch: Watched,
    enabled: Gate,
    cancel: Cancel,
    credential: Secret<String>,
    identity: Identity,
    recent: Option<Vec<JsValue>>,
    name: Option<String>,
}

impl Access {
    /// The token of the connection, while everything that allows its use holds.
    async fn authorized(&self) -> Result<Secret<String>> {
        require(
            (self.enabled)() && !self.cancel.is_cancelled(),
            409,
            "La atención de Slack está pausada",
        )?;
        let channel = self.watch.channel.clone();
        let excluded = self
            .slack
            .store
            .read(move |sql| is_excluded_any(sql, "slack", None, &[("conversation", &channel)]));
        require(!excluded.await?, 403, "Canal reservado")?;
        let mut within = self.within(None).await?;
        if within == Within::ByName {
            let (connector, channel) = (&self.watch.connector, &self.watch.channel);
            let name = self.slack.channel_name(connector, channel, &self.cancel);
            within = self.within(Some(name.await?)).await?;
        }
        require(
            within == Within::Yes,
            409,
            "El canal ya no pertenece a la conexión del proyecto",
        )?;
        let token = self.slack.token(&self.watch.connector)?;
        token.ok_or_else(|| refused(409, "Falta la cuenta de Slack"))
    }

    async fn within(&self, name: Option<Option<String>>) -> Result<Within> {
        let (project, watch) = (self.project.clone(), self.watch.clone());
        self.slack
            .store
            .read(move |sql| {
                let name = name.as_ref().map(Option::as_deref);
                channel_within_project(sql, &project, &watch.connector, &watch.channel, name)
            })
            .await
    }

    async fn api(&self, method: &str, args: &[(&str, &str)], write: bool) -> Result<JsValue> {
        require(
            !self.cancel.is_cancelled(),
            500,
            "This operation was aborted",
        )?;
        let bucket = format!("{}/{method}", self.watch.team);
        let now = self.slack.store.context.clock.now_ms();
        let waits = {
            let cooldown = self.slack.cooldown.lock();
            let cooldown = cooldown.unwrap_or_else(PoisonError::into_inner);
            cooldown.get(&bucket).is_some_and(|until| *until > now)
        };
        require(
            !waits,
            429,
            "Slack pidió una pausa antes de la próxima lectura",
        )?;
        require((self.enabled)(), 409, "La conexión está pausada")?;
        let mut url = format!("https://slack.com/api/{method}");
        let mut headers = vec![(
            "Authorization",
            format!("Bearer {}", self.credential.expose()),
        )];
        let mut body = None;
        if write {
            let type_ = "application/json; charset=utf-8".to_owned();
            headers.push(("Content-Type", type_));
            let field = |(key, value): &(&str, &str)| {
                let value = JsValue::String((*value).into());
                ((*key).into(), value)
            };
            body = Some(WebBody::Json(JsValue::Object(
                args.iter().map(field).collect(),
            )));
        } else {
            let query = Serializer::new(String::new()).extend_pairs(args).finish();
            url = format!("{url}?{query}");
        }
        let request = WebRequest {
            method: if write { "POST" } else { "GET" },
            url,
            headers,
            body,
            timeout: SEND_TIMEOUT,
        };
        let answer = send(self.slack.web.as_ref(), request, &self.cancel).await?;
        if answer.status == 429 {
            let asked = answer.header("retry-after").and_then(|v| v.parse().ok());
            let seconds: f64 = asked.filter(|s| *s != 0.0).unwrap_or(60.0);
            let pause = (seconds.max(1.0) * 1000.0) as i64;
            // Counted from the answer, not from the request.
            let answered = self.slack.store.context.clock.now_ms();
            let cooldown = self.slack.cooldown.lock();
            let mut cooldown = cooldown.unwrap_or_else(PoisonError::into_inner);
            cooldown.insert(bucket, answered.saturating_add(pause));
            drop(cooldown);
            if write {
                let message = "Slack rechazó el envío por límite de frecuencia";
                return Err(ContractError::coded(429, message, "slack_rejected").into());
            }
        }
        if !answer.ok() {
            let status = if answer.status == 429 { 429 } else { 503 };
            let message = format!("Slack no está disponible (HTTP {})", answer.status);
            return Err(refused(status, message));
        }
        let data = answer.json().map_err(failed)?;
        if !truthy(data.get("ok")) {
            let code = string(data.get("error")).unwrap_or_default();
            let status = if code == "thread_not_found" { 404 } else { 409 };
            let shown: String = code
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .take(50)
                .collect();
            let mut error =
                ContractError::new(status, format!("Slack no confirmó la operación ({shown})"));
            if write && REJECTED.contains(&code.as_str()) {
                error.code = Some("slack_rejected".to_owned());
            }
            return Err(error.into());
        }
        Ok(data)
    }

    /// Every page of a listing of messages.
    async fn pages(&self, method: &str, args: &[(&str, &str)]) -> Result<Vec<JsValue>> {
        let mut messages = Vec::new();
        let mut cursors: Vec<String> = Vec::new();
        let mut cursor = String::new();
        loop {
            let limit = PAGE_LIMIT.to_string();
            let mut asked = args.to_vec();
            asked.push(("limit", &limit));
            if !cursor.is_empty() {
                asked.push(("cursor", &cursor));
            }
            let page = self.api(method, &asked, false).await?;
            if let Some(JsValue::Array(found)) = page.get("messages") {
                messages.extend(found.iter().cloned());
            }
            let next = page.get("response_metadata");
            cursor = next
                .and_then(|m| string(m.get("next_cursor")))
                .unwrap_or_default();
            require(
                !(truthy(page.get("has_more")) && cursor.is_empty())
                    && !cursors.contains(&cursor)
                    && cursors.len() < PAGE_LIMIT,
                503,
                "Lectura incompleta del canal de Slack",
            )?;
            if cursor.is_empty() {
                return Ok(messages);
            }
            cursors.push(cursor.clone());
        }
    }

    async fn read_thread(&mut self, ts: &str, refresh: bool) -> Result<SlackRead> {
        require(is_stamp(ts), 422, "Identificador de hilo inválido")?;
        let channel = self.watch.channel.clone();
        let cached = self
            .recent
            .iter()
            .flatten()
            .find(|m| field(m, "ts") == ts && !truthy(m.get("reply_count")));
        let messages = match cached.filter(|_| !refresh) {
            Some(cached) => vec![cached.clone()],
            None => {
                let args = [("channel", channel.as_str()), ("ts", ts)];
                self.pages("conversations.replies", &args).await?
            }
        };
        let last = messages.last().map(|m| field(m, "ts"));
        let last = last
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| ts.to_owned());
        let history = match &self.recent {
            Some(recent) => recent.clone(),
            None => {
                let args = [("channel", channel.as_str()), ("oldest", last.as_str())];
                self.pages("conversations.history", &args).await?
            }
        };
        // A reply posted in the channel is attributable when it links the thread.
        let link = format!("/archives/{channel}/p{}", ts.replacen('.', "", 1));
        let after: f64 = last.parse().unwrap_or(f64::NAN);
        let mut all = messages;
        all.extend(history.into_iter().filter(|m| {
            let user = field(m, "user");
            stamp_of(m) > after
                && !truthy(m.get("thread_ts"))
                && (user == self.watch.owner || self.watch.colleague(&user))
                && field(m, "text").contains(&link)
        }));
        let assistant = self
            .identity
            .bot
            .as_ref()
            .and(self.identity.user.as_deref());
        let mut read = inspect_thread(&self.watch, ts, &all, assistant);
        if let Some(signal) = &mut read.signal {
            if self.name.is_none() {
                let args = [("channel", channel.as_str())];
                let info = self.api("conversations.info", &args, false).await.ok();
                let found = info
                    .as_ref()
                    .and_then(|i| i.get("channel"))
                    .and_then(|c| string(c.get("name")));
                self.name = Some(found.filter(|n| !n.is_empty()).unwrap_or(channel.clone()));
            }
            let source = &mut signal.source;
            source.set("channel_name", json!(self.name));
            if let Some(user) = &self.identity.user {
                source.set("sender", json!(user));
            }
            source.set("as_bot", self.identity.bot.is_some());
            let part = |value: &Option<String>| match value {
                Some(value) => JsValue::String(value.as_str().into()),
                None => JsValue::Null,
            };
            read.fingerprint = digest(&JsValue::Array(vec![
                JsValue::String(read.fingerprint.as_str().into()),
                part(&self.identity.user),
                part(&self.identity.bot),
            ]));
            signal.fingerprint.clone_from(&read.fingerprint);
        }
        Ok(read)
    }

    async fn post(&mut self, ts: &str, text: &str, request: &str) -> Result<String> {
        let mut unchanged = is_stamp(ts);
        if unchanged {
            let current = self.authorized().await?;
            unchanged = current.expose() == self.credential.expose();
        }
        require(unchanged, 409, "La autorización del hilo cambió")?;
        let args = [
            ("channel", self.watch.channel.as_str()),
            ("thread_ts", ts),
            ("text", text),
            ("client_msg_id", request),
            ("unfurl_links", "false"),
            ("unfurl_media", "false"),
        ];
        let result = self.api("chat.postMessage", &args, true).await?;
        let posted = string(result.get("ts")).filter(|t| is_stamp(t));
        posted.ok_or_else(|| refused(502, "Slack no confirmó el mensaje"))
    }
}

impl Channel for Access {
    fn roots(&mut self, since: i64) -> Reply<'_, Vec<String>, Error> {
        Box::pin(async move {
            let oldest = hub_js::format_number(since as f64 / 1000.0);
            let args = [
                ("channel", self.watch.channel.as_str()),
                ("oldest", &oldest),
            ];
            let recent = self.pages("conversations.history", &args).await?;
            let mut roots: Vec<String> = Vec::new();
            for message in &recent {
                let subtype = field(message, "subtype");
                if !subtype.is_empty() && subtype != "thread_broadcast" {
                    continue;
                }
                let thread = field(message, "thread_ts");
                let root = if thread.is_empty() {
                    field(message, "ts")
                } else {
                    thread
                };
                if is_stamp(&root) && !roots.contains(&root) {
                    roots.push(root);
                }
            }
            self.recent = Some(recent);
            Ok(roots)
        })
    }

    fn thread<'a>(&'a mut self, ts: &'a str, refresh: bool) -> Reply<'a, SlackRead, Error> {
        Box::pin(self.read_thread(ts, refresh))
    }

    fn send<'a>(
        &'a mut self,
        ts: &'a str,
        text: &'a str,
        request: &'a str,
    ) -> Reply<'a, String, Error> {
        Box::pin(self.post(ts, text, request))
    }
}
