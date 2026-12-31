//! Mail of a Google account: one `message` source per Gmail message, so that a reply never
//! versions its thread again.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use base64::Engine as _;
use base64::alphabet::URL_SAFE;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use encoding_rs::Encoding;
use hub_contracts::ContractError;
use hub_contracts::schema::string as text_schema;
use hub_js::{JsValue, parse_date};
use hub_store::Param;
use regress::Regex;
use sha2::{Digest, Sha256};
use url::Url;

use crate::connectors::google_auth::GMAIL_SCOPE;
use crate::connectors::http::{Failed, Login, encode_component};
use crate::connectors::jobs::Import;
use crate::connectors::mail_text::{Address, addresses, html_to_text, strip_quoted, tidy};
use crate::connectors::values::{filled, given, items, or_null, present, shown};
use crate::data::{Data, head, js, list, object, string, to_text};
use crate::decisions::exclusions::is_excluded_any;
use crate::decisions::exclusions::{CONTROL_HEADER, referenced_message_ids};
use crate::module::JobFailure;
use crate::projects::files::{file_text, mime};
use crate::projects::sources::{self, FRAGMENT_UNITS};
use crate::redact;
use crate::sql::{jsons, write, write_blocking};
use crate::transcriptions::transcript::split_text;

const API: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
/// Everything except these system labels and the promotions and social tabs.
const EXCLUDED_LABELS: [&str; 6] = [
    "SPAM",
    "TRASH",
    "DRAFT",
    "CHAT",
    "CATEGORY_PROMOTIONS",
    "CATEGORY_SOCIAL",
];
const LIST_QUERY: &str = "-category:promotions -category:social";
/// What a first import reads.
const WINDOW_DAYS: i64 = 90;
const MAX_BODY: usize = 200_000;
const MAX_ATTACHMENT: f64 = 25_000_000.0;
/// The header of the control messages of the hub, which are never read.
static TEXT_ATTACHMENT: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags(r"\.(txt|md|csv|tsv|json|log|ya?ml)$", "i").ok());
static PDF_NAME: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::with_flags(r"\.pdf$", "i").ok());
static AUTOMATED_SENDER: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let source = r"(^|[._-])(no-?reply|do-?not-?reply)([+._-]|@)|^(notifications?|mailer-daemon|postmaster|bounces?)([+._-]|@)";
    Regex::with_flags(source, "i").ok()
});
static BULK: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags(r"^(bulk|list|junk)$", "i").ok());
static ATTACHED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags(r"^attachment", "i").ok());
static CHARSET: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::with_flags(r#"charset="?([^";\s]+)"#, "i").ok());

impl From<crate::error::Error> for Failed {
    fn from(error: crate::error::Error) -> Self {
        JobFailure::from(error).into()
    }
}

fn matches(pattern: &Option<Regex>, text: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.find(text).is_some())
}

fn excluded_label(label: &JsValue) -> bool {
    string(Some(label)).is_some_and(|label| EXCLUDED_LABELS.contains(&label.as_str()))
}

/// The value of the first header called `name`.
fn header(part: &JsValue, name: &str) -> Option<String> {
    let headers = items(part.get("headers"));
    let found = headers
        .iter()
        .find(|header| hub_js::lower(&shown(header.get("name"))) == hub_js::lower(name));
    found.and_then(|header| string(header.get("value")))
}

/// `after:` and `before:` take epoch seconds, which avoids the time zone of the mailbox.
fn search_query(since: &str, until: Option<&str>) -> String {
    let seconds = |text: &str| match parse_date(text) {
        Some(millis) => millis.div_euclid(1000).to_string(),
        None => "NaN".to_owned(),
    };
    let mut query = format!("after:{}", seconds(since));
    if let Some(until) = until.filter(|until| !until.is_empty()) {
        query.push_str(&format!(" before:{}", seconds(until)));
    }
    format!("{query} {LIST_QUERY}")
}

/// Base64 in either alphabet, with or without padding, as `Buffer.from` reads it.
pub(crate) fn decode(data: &str) -> Vec<u8> {
    let config = GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true);
    let engine = GeneralPurpose::new(&URL_SAFE, config);
    let mut clean: String = data
        .chars()
        .take_while(|char| *char != '=')
        .filter_map(|char| match char {
            '+' => Some('-'),
            '/' => Some('_'),
            char if char.is_ascii_alphanumeric() || matches!(char, '-' | '_') => Some(char),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    engine.decode(clean).unwrap_or_default()
}

/// The text of a part as `TextDecoder` reads it; a label it does not know is read as UTF-8, mark
/// included.
fn text_of(data: &[u8], charset: &str) -> String {
    match Encoding::for_label_no_replacement(charset.as_bytes()) {
        Some(encoding) => encoding.decode_with_bom_removal(data).0.into_owned(),
        None => String::from_utf8_lossy(data).into_owned(),
    }
}

/// An attachment as the message lists it; `data` only for the ones that are imported.
struct MailFile {
    /// Credentials removed from the name.
    redacted: usize,
    filename: String,
    mime_type: String,
    size: f64,
    status: &'static str,
    data: Option<Vec<u8>>,
}

impl MailFile {
    fn listed(&self) -> JsValue {
        object([
            ("filename", js(self.filename.as_str())),
            ("mime_type", js(self.mime_type.as_str())),
            ("size", JsValue::Number(self.size)),
            ("status", js(self.status)),
        ])
    }
}

fn optional(value: Option<&str>) -> JsValue {
    value.map_or(JsValue::Null, js)
}

fn line(label: &str, list: &[Address]) -> String {
    if list.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = list
        .iter()
        .map(|one| match !one.name.is_empty() && one.name != one.email {
            true => format!("{} <{}>", one.name, one.email),
            false => one.email.clone(),
        })
        .collect();
    format!("{label}: {}", shown.join(", "))
}

fn address_value(address: &Address) -> JsValue {
    object([
        ("name", js(address.name.as_str())),
        ("email", js(address.email.as_str())),
    ])
}

struct Page {
    ids: Vec<String>,
    next: Option<String>,
}

/// Times a mail is taken up before it is left out, so that one that always fails does not stop the
/// mailbox for good.
const ATTEMPTS: u32 = 5;
/// The mails left out that the state of a source lists, the latest ones. All of them are stored, so
/// that a page holding more than these can still be recorded.
pub(crate) const OMITTED_SHOWN: usize = 20;

const STORED_MAIL: &str =
    "SELECT entity_id FROM sources WHERE provider='google' AND account=$1 AND external_id=$2";

impl Import<'_> {
    /// The setting of a mail that still lacks attachments or relations: how many times it was
    /// started and the steps already made, which resuming does not repeat.
    fn pending_key(&self, id: &str) -> String {
        format!("gmail_pending:{}:{id}", self.connector.id)
    }

    /// `resumed` keeps the steps made before; a mail imported anew starts without any.
    async fn mark_pending(&self, id: &str, resumed: bool) -> Result<(), Failed> {
        let key = self.pending_key(id);
        write(&self.store.context.db, move |sql| {
            sql.query(
                "INSERT INTO settings(key,value) VALUES($1,'{\"tries\":1,\"done\":[]}') ON \
                 CONFLICT(key) DO UPDATE SET value=json_set(settings.value,'$.tries',\
                 json_extract(settings.value,'$.tries')+1,'$.done',json(CASE WHEN $2 THEN \
                 json_extract(settings.value,'$.done') ELSE '[]' END))",
                &[key.into(), Param::Number(f64::from(u8::from(resumed)))],
            )?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    /// Counts against a mail a download that Gmail answered with an error or with a body that cannot
    /// be read, unless it is about the
    /// account or its quota. The status is not passed on: the history reads a 404 as an expired
    /// window.
    async fn counted(&self, id: &str, resumed: bool, failed: Failed) -> Result<Failed, Failed> {
        if matches!(failed.status, None | Some(401 | 403 | 429)) {
            return Ok(failed);
        }
        self.mark_pending(id, resumed).await?;
        Ok(Failed::from(failed.failure))
    }

    /// The steps already made for a mail left halfway.
    async fn steps(&self, id: &str) -> Result<HashSet<String>, Failed> {
        let key = self.pending_key(id);
        let query = "SELECT j.value AS step FROM settings s,json_each(s.value,'$.done') j WHERE \
                     s.key=$1";
        let rows = self
            .store
            .read(move |sql| jsons(&sql.query(query, &[key.into()])?))
            .await?;
        Ok(items(Some(&rows))
            .iter()
            .map(|row| shown(row.get("step")))
            .collect())
    }

    async fn made(&self, id: &str, step: String) -> Result<(), Failed> {
        let key = self.pending_key(id);
        write(&self.store.context.db, move |sql| {
            let query = "UPDATE settings SET value=json_insert(value,'$.done[#]',$2) WHERE key=$1";
            sql.query(query, &[key.into(), step.into()])?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn clear_pending(&self, id: &str) -> Result<(), Failed> {
        let key = self.pending_key(id);
        write(&self.store.context.db, move |sql| {
            sql.query("DELETE FROM settings WHERE key=$1", &[key.into()])?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    async fn tries(&self, id: &str) -> Result<f64, Failed> {
        let key = self.pending_key(id);
        let tries = self.store.read(move |sql| {
            let query = "SELECT json_extract(value,'$.tries') AS tries FROM settings WHERE key=$1";
            let rows = sql.query(query, &[key.into()])?;
            Ok(rows.first().and_then(|row| row.number("tries")))
        });
        Ok(tries.await?.unwrap_or_default())
    }

    /// The ids of the mails left out, oldest first.
    async fn omitted(&self) -> Result<Vec<String>, Failed> {
        let key = omitted_key(&self.connector.id);
        let query = "SELECT j.value->>'id' AS id FROM settings s,json_each(s.value) j WHERE \
                     s.key=$1 ORDER BY j.key";
        let rows = self
            .store
            .read(move |sql| jsons(&sql.query(query, &[key.into()])?))
            .await?;
        Ok(items(Some(&rows))
            .iter()
            .map(|row| shown(row.get("id")))
            .collect())
    }

    /// Leaves a mail out: records it where the state of the source shows it and forgets its mark.
    async fn omit(&self, id: &str) -> Result<(), Failed> {
        let at = self.at(self.store.context.clock.now_ms())?;
        let stored = self.stored(id).await?.is_some();
        let (key, mark) = (omitted_key(&self.connector.id), self.pending_key(id));
        let id = id.to_owned();
        write(&self.store.context.db, move |sql| {
            let rows = sql.query(
                "SELECT value FROM settings WHERE key=$1",
                &[key.as_str().into()],
            )?;
            let kept = rows.first().map_or(Ok(None), |row| row.json("value"))?;
            let mut kept = items(kept);
            kept.push(object([
                ("id", js(id.as_str())),
                ("stored", js(stored)),
                ("at", js(at.as_str())),
            ]));
            let query = "INSERT INTO settings(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE \
                         SET value=excluded.value";
            sql.query(query, &[key.into(), Param::Json(JsValue::Array(kept))])?;
            sql.query("DELETE FROM settings WHERE key=$1", &[mark.into()])?;
            Ok(())
        })
        .await?;
        let warning = "Se omitió un correo de Gmail que falló en todos los intentos";
        let progress = object([("gmail_warning", js(warning))]);
        Ok(self.run.progress(progress).await?)
    }

    /// Imports a mail. One that failed for the last time is left out instead of failing the job.
    async fn take(&self, id: &str, mailbox: &str, resumed: bool) -> Result<bool, Failed> {
        match self.import_message(id, mailbox, resumed).await {
            Ok(imported) => Ok(imported),
            Err(failed) => {
                let cancelled = self.run.check().is_err() || self.run.cancel().is_cancelled();
                if cancelled || self.tries(id).await? < f64::from(ATTEMPTS) {
                    return Err(failed);
                }
                self.omit(id).await?;
                Ok(false)
            }
        }
    }

    /// The entity of a stored mail; `None` once the person removed it.
    async fn stored(&self, id: &str) -> Result<Option<String>, Failed> {
        let account = self.connector.id.clone();
        let external = format!("gmail:{id}");
        let entity = self.store.read(move |sql| {
            let rows = sql.query(STORED_MAIL, &[account.into(), external.into()])?;
            Ok(rows
                .first()
                .and_then(|row| row.text("entity_id"))
                .map(str::to_owned))
        });
        Ok(entity.await?)
    }

    /// Keeps an attachment only while its mail is stored, both seen by the same transaction.
    async fn keep_attachment(&self, input: Data, mail: &str) -> Result<Option<String>, Failed> {
        let input = input.into_value().to_serde();
        let account = self.connector.id.clone();
        let external = format!("gmail:{mail}");
        let kept = self.store.with_originals(move |store| {
            let prepared = sources::prepare(Some(&input))?;
            let directory = store.context.directory.clone();
            let entity = write_blocking(&store.context.db, move |sql| {
                let rows = sql.query(STORED_MAIL, &[account.into(), external.into()])?;
                if rows.is_empty() {
                    return Ok(None);
                }
                let actor = "connector:google";
                let imported = sources::ingest(sql, &directory, &prepared, actor, false)?;
                Ok(Some(imported.entity_id))
            })?;
            if entity.is_some() {
                store.changed();
            }
            Ok(entity)
        });
        Ok(kept.await.map_err(JobFailure::from)?)
    }

    /// Mails left halfway that are still to be finished.
    async fn pending(&self) -> Result<Vec<String>, Failed> {
        self.marked("<").await
    }

    /// Mails whose mark used up its attempts.
    async fn exhausted(&self) -> Result<Vec<String>, Failed> {
        self.marked(">=").await
    }

    async fn marked(&self, tries: &str) -> Result<Vec<String>, Failed> {
        let prefix = self.pending_key("");
        let query = format!(
            "SELECT substr(key,length($1)+1) AS id FROM settings WHERE instr(key,$1)=1 AND \
             json_extract(value,'$.tries'){tries}$2 ORDER BY key"
        );
        let params = [prefix.into(), Param::Number(ATTEMPTS.into())];
        let rows = self
            .store
            .read(move |sql| jsons(&sql.query(&query, &params)?))
            .await?;
        Ok(items(Some(&rows))
            .iter()
            .map(|row| shown(row.get("id")))
            .collect())
    }

    /// Finishes what a cut left halfway and no listing names again. A mail the person removed
    /// meanwhile stays removed.
    async fn finish_pending(&self, mailbox: &str) -> Result<u32, Failed> {
        let mut finished = 0;
        // A cut during the last attempt leaves a mark that nobody else takes up.
        for id in self.exhausted().await? {
            self.omit(&id).await?;
        }
        for id in self.pending().await? {
            self.run.check()?;
            if self.stored(&id).await?.is_some() && self.take(&id, mailbox, true).await? {
                finished += 1;
            } else {
                self.clear_pending(&id).await?;
            }
        }
        Ok(finished)
    }

    async fn mail(&self, url: &str) -> Result<JsValue, Failed> {
        let bearer = self.bearer();
        self.http.exchange(url, Login::Bearer(&bearer), None).await
    }

    async fn profile(&self) -> Result<JsValue, Failed> {
        self.mail(&format!("{API}/profile")).await
    }

    async fn checkpoint(&self, state: &Data) -> Result<(), Failed> {
        let mut cursor = Data::new(Some(&self.connector.cursor));
        cursor.put("gmail".into(), state.value().clone());
        let (id, saved) = (self.connector.id.clone(), cursor.into_value());
        let query = "UPDATE connectors SET cursor=$2 WHERE id=$1";
        write(&self.store.context.db, move |sql| {
            sql.query(query, &[id.into(), Param::Json(saved)])?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    /// Reads what arrived since the last run. The first one lists the last [`WINDOW_DAYS`] days,
    /// fixed when the listing starts, and keeps the `historyId` taken before it. A 404 of the
    /// history means its window expired: the listing starts again, skipping what is stored.
    pub(super) async fn gmail(&self) -> Result<(), JobFailure> {
        self.gmail_sync().await.map_err(|failed| failed.failure)
    }

    async fn gmail_sync(&self) -> Result<(), Failed> {
        let granted = self.google.granted(&self.connector.id, GMAIL_SCOPE)?;
        if !granted {
            let message = "Reconectá Google y autorizá la lectura de Gmail";
            return Err(JobFailure::from(ContractError::new(409, message)).into());
        }
        let mut state = Data::new(self.connector.cursor.get("gmail"));
        if !state.truthy("mailbox") {
            let profile = self.profile().await?;
            let address = given(profile.get("emailAddress")).map(to_text);
            let address = hub_js::lower(&address.unwrap_or_default()).into_owned();
            state.set("mailbox", address);
        }
        let mailbox = state.string("mailbox").unwrap_or_default();
        let mut imported = 0;
        if state.truthy("history_id") {
            match self.history(&mut state, &mailbox, &mut imported).await {
                Ok(()) => {}
                Err(failed) if failed.status == Some(404) => {
                    state.remove("history_id");
                    let warning = "Gmail ya no conserva el historial desde la última revisión; se vuelve a recorrer el buzón sin duplicar correos";
                    let progress = object([("gmail_warning", js(warning))]);
                    self.run.progress(progress).await?;
                }
                Err(failed) => return Err(failed),
            }
        }
        if !state.truthy("history_id") {
            if given(state.get("backfill")).is_none() {
                let profile = self.profile().await?;
                let now = self.store.context.clock.now_ms();
                let since = self.at(now - WINDOW_DAYS * 86_400_000)?;
                let history = shown(profile.get("historyId"));
                let backfill = object([("history_id", js(history)), ("since", js(since))]);
                state.put("backfill".into(), backfill);
            }
            let mut backfill = Data::new(state.get("backfill"));
            loop {
                let since = backfill.string("since").unwrap_or_default();
                let token = backfill.string("page_token");
                let query = search_query(&since, None);
                let page = self.list_messages(&query, token.as_deref()).await?;
                imported += self.import_new(&page.ids, &mailbox).await?;
                match &page.next {
                    Some(next) => backfill.set("page_token", next.as_str()),
                    None => drop(backfill.remove("page_token")),
                }
                state.put("backfill".into(), backfill.value().clone());
                self.checkpoint(&state).await?;
                let progress =
                    object([("stage", js("gmail_backfill")), ("imported", js(imported))]);
                self.run.progress(progress).await?;
                if !backfill.truthy("page_token") {
                    break;
                }
            }
            let history = backfill.get("history_id").cloned();
            state.put("history_id".into(), history.unwrap_or(JsValue::Null));
            state.remove("backfill");
        }
        imported += self.finish_pending(&mailbox).await?;
        let now = self.at(self.store.context.clock.now_ms())?;
        state.set("polled_at", now);
        self.checkpoint(&state).await?;
        let progress = object([("stage", js("complete")), ("imported", js(imported))]);
        Ok(self.run.progress(progress).await?)
    }

    /// The messages added since the `historyId` of `state`, which advances to the last one.
    async fn history(
        &self,
        state: &mut Data,
        mailbox: &str,
        imported: &mut u32,
    ) -> Result<(), Failed> {
        let start = state.string("history_id");
        let start = start.or_else(|| state.get("history_id").map(to_text));
        let start = start.unwrap_or_default();
        let mut latest = state.get("history_id").cloned().unwrap_or(JsValue::Null);
        let mut token = String::new();
        loop {
            let mut url = Url::parse(&format!("{API}/history"))
                .map_err(|_| JobFailure::from(ContractError::internal()))?;
            url.query_pairs_mut()
                .append_pair("startHistoryId", &start)
                .append_pair("historyTypes", "messageAdded")
                .append_pair("maxResults", "500");
            if !token.is_empty() {
                url.query_pairs_mut().append_pair("pageToken", &token);
            }
            let page = self.mail(url.as_str()).await?;
            // Saved drafts add a message each time; their labels, when present, avoid reading them.
            let mut seen = HashSet::new();
            let ids: Vec<String> = items(page.get("history"))
                .iter()
                .flat_map(|record| items(record.get("messagesAdded")))
                .filter_map(|added| {
                    let message = added.get("message")?;
                    if items(message.get("labelIds")).iter().any(excluded_label) {
                        return None;
                    }
                    filled(message.get("id")).map(to_text)
                })
                .filter(|id| seen.insert(id.clone()))
                .collect();
            *imported += self.import_new(&ids, mailbox).await?;
            if let Some(history) = filled(page.get("historyId")) {
                latest = js(to_text(history));
            }
            token = given(page.get("nextPageToken"))
                .map(to_text)
                .unwrap_or_default();
            if token.is_empty() {
                break;
            }
        }
        state.put("history_id".into(), latest);
        Ok(())
    }

    /// Imports the mail of an older period. The cursor of the history is not moved.
    pub(super) async fn gmail_range(&self, since: &str, until: &str) -> Result<u32, JobFailure> {
        let range = async {
            let known = self.connector.cursor.get("gmail");
            let known = given(known.and_then(|state| state.get("mailbox")));
            let mailbox = match known {
                Some(mailbox) => to_text(mailbox),
                None => {
                    let profile = self.profile().await?;
                    let address = given(profile.get("emailAddress")).map(to_text);
                    hub_js::lower(&address.unwrap_or_default()).into_owned()
                }
            };
            let mut imported = 0;
            let mut token: Option<String> = None;
            loop {
                let query = search_query(since, Some(until));
                let page = self.list_messages(&query, token.as_deref()).await?;
                imported += self.import_new(&page.ids, &mailbox).await?;
                token = page.next;
                let progress = object([
                    ("stage", js("gmail_range")),
                    ("gmail_imported", js(imported)),
                ]);
                self.run.progress(progress).await?;
                if token.is_none() {
                    return Ok::<_, Failed>(imported);
                }
            }
        };
        range.await.map_err(|failed| failed.failure)
    }

    async fn list_messages(&self, query: &str, token: Option<&str>) -> Result<Page, Failed> {
        let mut url = Url::parse(&format!("{API}/messages"))
            .map_err(|_| JobFailure::from(ContractError::internal()))?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("maxResults", "500");
        if let Some(token) = token.filter(|token| !token.is_empty()) {
            url.query_pairs_mut().append_pair("pageToken", token);
        }
        let page = self.mail(url.as_str()).await?;
        let ids = items(page.get("messages"))
            .iter()
            .filter_map(|message| filled(message.get("id")).map(to_text))
            .collect();
        let next = filled(page.get("nextPageToken")).map(to_text);
        Ok(Page { ids, next })
    }

    /// Gmail messages do not change, so a stored one is never fetched again.
    async fn import_new(&self, ids: &[String], mailbox: &str) -> Result<u32, Failed> {
        let account = self.connector.id.clone();
        let wanted = list(ids.iter().map(|id| format!("gmail:{id}")));
        let query = "SELECT external_id FROM sources WHERE provider='google' AND account=$1\n    \
                     AND external_id IN (SELECT value FROM json_each($2))";
        let rows = self
            .store
            .read(move |sql| jsons(&sql.query(query, &[account.into(), wanted])?))
            .await?;
        let mut known: HashSet<String> = items(Some(&rows))
            .iter()
            .map(|row| shown(row.get("external_id")))
            .collect();
        let mut resumed = HashSet::new();
        for id in self.pending().await? {
            if known.remove(&format!("gmail:{id}")) {
                resumed.insert(id);
            }
        }
        // A listing that starts again names the mails left out, which stay out.
        known.extend(self.omitted().await?.iter().map(|id| format!("gmail:{id}")));
        let mut imported = 0;
        for id in ids {
            self.run.check()?;
            let external = format!("gmail:{id}");
            if known.contains(&external) {
                continue;
            }
            let refs = vec![("message", id.clone())];
            let resumed = resumed.contains(id);
            if !self.control(mailbox, refs).await? && self.take(id, mailbox, resumed).await? {
                imported += 1;
            } else {
                self.clear_pending(id).await?;
            }
            known.insert(external);
        }
        Ok(imported)
    }

    /// Whether any reference belongs to a control message of the hub.
    async fn control(
        &self,
        mailbox: &str,
        refs: Vec<(&'static str, String)>,
    ) -> Result<bool, Failed> {
        let mailbox = mailbox.to_owned();
        let found = self.store.read(move |sql| {
            let refs: Vec<(&str, &str)> = refs.iter().map(|(k, id)| (*k, id.as_str())).collect();
            is_excluded_any(sql, "gmail", Some(&mailbox), &refs)
        });
        Ok(found.await?)
    }

    /// Whether the message was imported. It is classified by its headers, before any attachment
    /// is read or anything is kept.
    ///
    /// A `resumed` mail is already stored: only the steps it lacks are made, and nothing once the
    /// person removed it.
    async fn import_message(&self, id: &str, mailbox: &str, resumed: bool) -> Result<bool, Failed> {
        let url = format!("{API}/messages/{}?format=full", encode_component(id));
        let message = match self.mail(&url).await {
            Ok(message) => message,
            Err(failed) if failed.status == Some(404) => return Ok(false),
            Err(failed) => return Err(self.counted(id, resumed, failed).await?),
        };
        let labels = items(message.get("labelIds"));
        if labels.iter().any(excluded_label) {
            return Ok(false);
        }
        let payload = message.get("payload").cloned().unwrap_or(JsValue::Null);
        let header = |name: &str| header(&payload, name);
        if header(CONTROL_HEADER).is_some() {
            return Ok(false);
        }
        let native = given(message.get("id")).map(to_text).unwrap_or_default();
        let mut refs = vec![("message", native)];
        if let Some(thread) = filled(message.get("threadId")) {
            refs.push(("thread", to_text(thread)));
        }
        let cited = ["Message-ID", "In-Reply-To", "References"].map(header);
        let cited = referenced_message_ids(cited);
        refs.extend(cited.into_iter().map(|id| ("rfc_message_id", id)));
        if self.control(mailbox, refs).await? {
            return Ok(false);
        }

        let listed_of = |name: &str| addresses(&header(name).unwrap_or_default());
        let from = listed_of("From").into_iter().next();
        let (to, cc) = (listed_of("To"), listed_of("Cc"));
        let subject = header("Subject").unwrap_or_default();
        let (subject, in_subject) = redact::mail(hub_contracts::memory::trimmed(&subject));
        let subject = head(&subject, 500).to_string_lossy();
        let subject = match subject.is_empty() {
            true => "(sin asunto)".to_owned(),
            false => subject,
        };
        let internal = message.get("internalDate").map(to_text);
        let internal = internal.and_then(|text| text.parse::<i64>().ok());
        let occurred = internal
            .filter(|millis| *millis != 0)
            .or_else(|| parse_date(&header("Date").unwrap_or_default()).filter(|at| *at != 0))
            .unwrap_or_else(|| self.store.context.clock.now_ms());
        let occurred = self.at(occurred)?;
        let filled_header = |name: &str| header(name).filter(|value| !value.is_empty());
        let automated = filled_header("List-Unsubscribe").is_some()
            || header("Auto-Submitted").is_some_and(|value| hub_js::lower(&value) != "no")
            || matches(&BULK, &header("Precedence").unwrap_or_default())
            || from
                .as_ref()
                .is_some_and(|from| matches(&AUTOMATED_SENDER, &from.email));
        let (plain, mut files) = match self.read_parts(id, &payload).await {
            Ok(parts) => parts,
            Err(failed) => return Err(self.counted(id, resumed, failed).await?),
        };
        let body = head(&plain, MAX_BODY).to_string_lossy();
        let (body, in_body) = redact::mail(&body);
        let in_names: usize = files.iter().map(|file| file.redacted).sum();
        let redacted = in_subject + in_body + in_names;

        let sender = from.as_ref().filter(|_| !automated);
        let listed: Vec<&Address> = sender.into_iter().chain(&to).chain(&cc).collect();
        let mut seen = HashSet::new();
        let listed: Vec<&Address> = listed
            .into_iter()
            .filter(|one| seen.insert(one.email.clone()))
            .collect();
        let people = self.participants(&listed).await?;
        let speaker = sender.map(|from| format!("email:{}", from.email));

        let names: Vec<&str> = files.iter().map(|file| file.filename.as_str()).collect();
        let attached = match names.is_empty() {
            true => String::new(),
            false => format!("Adjuntos: {}", names.join(", ")),
        };
        let from_list: Vec<Address> = from.iter().cloned().collect();
        let summary = [
            line("De", &from_list),
            line("Para", &to),
            line("CC", &cc),
            format!("Asunto: {subject}"),
            attached,
        ];
        let summary: Vec<String> = summary.into_iter().filter(|one| !one.is_empty()).collect();
        let fragment = |text: JsValue, external: String, format: &str| {
            present([
                ("text", Some(text)),
                ("external_id", Some(js(external))),
                ("speaker", speaker.as_deref().map(js)),
                ("start_time", Some(js(occurred.as_str()))),
                ("metadata", Some(object([("format", js(format))]))),
            ])
        };
        let mut fragments = vec![fragment(
            js(summary.join("\n")),
            format!("{id}:header"),
            "gmail-header",
        )];
        for (index, part) in split_text(&body, FRAGMENT_UNITS).into_iter().enumerate() {
            let external = format!("{id}:body:{index}");
            fragments.push(fragment(JsValue::String(part.text), external, "gmail-body"));
        }

        let trimmed_header = |name: &str| {
            header(name).map(|value| hub_contracts::memory::trimmed(&value).to_owned())
        };
        let message_id = trimmed_header("Message-ID");
        let in_reply_to = trimmed_header("In-Reply-To");
        let attachments = JsValue::Array(files.iter().map(MailFile::listed).collect());
        let thread = or_null(message.get("threadId"));
        let thread_or_id = given(message.get("threadId")).map(to_text);
        let labels = JsValue::Array(labels);
        let to_values = JsValue::Array(to.iter().map(address_value).collect());
        let cc_values = JsValue::Array(cc.iter().map(address_value).collect());

        let mut input = self.source();
        input.set("external_id", format!("gmail:{id}"));
        input.set("kind", "message");
        input.set("title", subject.as_str());
        let url = format!(
            "https://mail.google.com/mail/?authuser={}#all/{}",
            encode_component(mailbox),
            encode_component(thread_or_id.as_deref().unwrap_or(id))
        );
        input.set("url", url);
        input.set("occurred_at", occurred.as_str());
        let participants = people.iter().map(|(_, value)| value.clone()).collect();
        input.put("participants".into(), JsValue::Array(participants));
        input.put("fragments".into(), JsValue::Array(fragments));
        let metadata = object([
            ("channel", js("gmail")),
            ("gmail_id", js(id)),
            ("thread_id", thread.clone()),
            ("message_id", optional(message_id.as_deref())),
            ("in_reply_to", optional(in_reply_to.as_deref())),
            ("from", from.as_ref().map_or(JsValue::Null, address_value)),
            ("to", to_values),
            ("cc", cc_values),
            ("labels", labels.clone()),
            ("automated", js(automated)),
            (
                "sent",
                js(items(Some(&labels))
                    .iter()
                    .any(|label| string(Some(label)).as_deref() == Some("SENT"))),
            ),
            ("attachments", attachments.clone()),
            ("redacted_secrets", js(redacted)),
        ]);
        input.put("metadata".into(), metadata);
        let raw = |name: &str| optional(header(name).as_deref());
        let headers = object([
            ("from", raw("From")),
            ("to", raw("To")),
            ("cc", raw("Cc")),
            ("subject", js(subject.as_str())),
            ("date", raw("Date")),
            ("message_id", optional(message_id.as_deref())),
            ("in_reply_to", optional(in_reply_to.as_deref())),
        ]);
        let original = object([
            ("format", js("gmail-message-v1")),
            ("id", js(id)),
            ("thread_id", thread),
            ("labels", labels),
            ("internal_date", or_null(message.get("internalDate"))),
            ("headers", headers),
            ("body", js(body.as_str())),
            ("attachments", attachments),
        ]);
        input.put("original".into(), original);
        self.mark_pending(id, resumed).await?;
        let entity = match resumed {
            true => self.stored(id).await?,
            false => Some(self.keep(input, false).await?.0),
        };
        let Some(entity) = entity else {
            self.clear_pending(id).await?;
            return Ok(false);
        };
        let done = self.steps(id).await?;

        // Recipients do not speak in the message; their identities make them take part.
        let account = self.connector.id.clone();
        let wanted = list(people.iter().map(|(email, _)| format!("email:{email}")));
        let query = "SELECT DISTINCT person_id FROM identities WHERE provider='google' AND \
                     account=$1\n    AND external_id IN (SELECT value FROM json_each($2))";
        let recipients = self
            .store
            .read(move |sql| jsons(&sql.query(query, &[account.into(), wanted])?))
            .await?;
        for row in items(Some(&recipients)) {
            let person = shown(row.get("person_id"));
            let step = format!("participant:{person}");
            if !done.contains(&step) {
                self.relate(&entity, &person, "participant").await?;
                self.made(id, step).await?;
            }
        }
        if !done.contains("replies") {
            self.link_replies(&entity, message_id.as_deref(), in_reply_to.as_deref())
                .await?;
            self.made(id, "replies".to_owned()).await?;
        }
        for (index, file) in files.iter_mut().enumerate() {
            let Some(data) = file.data.take() else {
                continue;
            };
            let (imported, linked) = (format!("file:{index}:"), format!("linked:{index}"));
            if done.contains(&linked) {
                continue;
            }
            let before = done.iter().find_map(|step| step.strip_prefix(&imported));
            let document = match before {
                Some(document) => {
                    let document = document.to_owned();
                    let query = "SELECT 1 FROM entities WHERE id=$1";
                    let kept = document.clone();
                    let found = self
                        .store
                        .read(move |sql| Ok(!sql.query(query, &[kept.into()])?.is_empty()));
                    found.await?.then_some(document)
                }
                None => {
                    let source = (subject.as_str(), from.as_ref(), occurred.as_str());
                    let document = self.attachment(id, file, data, source).await?;
                    if let Some(document) = &document {
                        self.made(id, format!("{imported}{document}")).await?;
                    }
                    document
                }
            };
            if let Some(document) = document {
                self.relate(&document, &entity, "email_attachment").await?;
                self.made(id, linked).await?;
            }
        }
        self.clear_pending(id).await?;
        Ok(true)
    }

    /// Messages arrive newest first in a listing: they are linked in both directions.
    async fn link_replies(
        &self,
        entity: &str,
        message_id: Option<&str>,
        in_reply_to: Option<&str>,
    ) -> Result<(), Failed> {
        let param = |value: Option<&str>| value.map_or(Param::Null, Param::from);
        let params = [
            Param::from(self.connector.id.as_str()),
            entity.into(),
            param(in_reply_to),
            param(message_id),
        ];
        let query = "SELECT s.entity_id,e.data->>'message_id' AS message_id FROM sources s JOIN \
                     entities e ON e.id=s.entity_id\n    WHERE s.provider='google' AND \
                     s.account=$1 AND s.external_id LIKE 'gmail:%' AND e.id<>$2\n    AND \
                     ((e.data->>'message_id')=$3 OR (e.data->>'in_reply_to')=$4)";
        let related = self
            .store
            .read(move |sql| jsons(&sql.query(query, &params)?))
            .await?;
        for row in items(Some(&related)) {
            let parent = string(row.get("message_id")).as_deref() == in_reply_to;
            let other = shown(row.get("entity_id"));
            let (from, to) = match parent {
                true => (entity, other.as_str()),
                false => (other.as_str(), entity),
            };
            self.relate(from, to, "reply_to").await?;
        }
        Ok(())
    }

    /// The people of the addresses. Display names are written by whoever sent the message: a
    /// stored address keeps the name and the origin of the address of its person.
    async fn participants(&self, listed: &[&Address]) -> Result<Vec<(String, JsValue)>, Failed> {
        let mut stored: HashMap<String, JsValue> = HashMap::new();
        if !listed.is_empty() {
            let emails = list(listed.iter().map(|one| one.email.as_str()));
            let query = "SELECT data->>'email' AS email,title,\n    data->>'email_source' AS \
                         email_source,data->'email_candidates' AS \"email_candidates:json\" FROM \
                         entities WHERE kind='person' AND data->>'merged_into' IS NULL\n    AND \
                         (data->>'email') IN (SELECT value FROM json_each($1))";
            let rows = self
                .store
                .read(move |sql| jsons(&sql.query(query, &[emails])?))
                .await?;
            for row in items(Some(&rows)) {
                stored.insert(shown(row.get("email")), row);
            }
        }
        let valid = text_schema().email();
        let people = listed.iter().map(|address| {
            let known = stored.get(&address.email);
            let of = |name: &str| filled(known.and_then(|row| row.get(name))).map(to_text);
            let name = of("title").unwrap_or_else(|| match address.name.is_empty() {
                true => address.email.clone(),
                false => address.name.clone(),
            });
            let source = of("email_source").unwrap_or_else(|| "gmail_header".to_owned());
            let candidates = known.and_then(|row| row.get("email_candidates"));
            let candidates = matches!(candidates, Some(JsValue::Array(_))).then(|| {
                let kept = items(candidates)
                    .into_iter()
                    .filter(|one| valid.parse(Some(&one.to_serde())).is_ok())
                    .take(30);
                JsValue::Array(kept.collect())
            });
            let person = present([
                ("external_id", Some(js(format!("email:{}", address.email)))),
                ("name", Some(js(name))),
                ("email", Some(js(address.email.as_str()))),
                ("identity_verified", Some(js(true))),
                ("email_source", Some(js(source))),
                ("email_candidates", candidates),
            ]);
            (address.email.clone(), person)
        });
        Ok(people.collect())
    }

    /// The readable body, plain text before HTML, and the PDF and plain text attachments.
    async fn read_parts(
        &self,
        message: &str,
        root: &JsValue,
    ) -> Result<(String, Vec<MailFile>), Failed> {
        let (mut plain, mut html, mut files) = (Vec::new(), Vec::new(), Vec::new());
        // Depth first, in the order of the message.
        let mut pending = vec![root.clone()];
        while let Some(part) = pending.pop() {
            self.run.check()?;
            let mime_type = given(part.get("mimeType")).map(to_text).unwrap_or_default();
            let mime_type = hub_js::lower(&mime_type).into_owned();
            let filename = given(part.get("filename")).map(to_text).unwrap_or_default();
            let filename = hub_contracts::memory::trimmed(&filename);
            // Inline images cited by Content-ID are logos and embedded pictures.
            if !filename.is_empty()
                && mime_type.starts_with("image/")
                && header(&part, "content-id").is_some_and(|id| !id.is_empty())
                && !matches(
                    &ATTACHED,
                    &header(&part, "content-disposition").unwrap_or_default(),
                )
            {
                continue;
            }
            if !filename.is_empty() {
                files.push(self.file(message, &part, filename, &mime_type).await?);
                continue;
            }
            if mime_type == "text/plain" || mime_type == "text/html" {
                let content_type = header(&part, "content-type").unwrap_or_default();
                let charset = CHARSET.as_ref().and_then(|form| form.find(&content_type));
                let charset = charset.and_then(|found| found.group(1));
                let charset = charset.map_or("utf-8", |range| &content_type[range]);
                let raw = self.part_data(message, &part).await?;
                let text = text_of(&raw, charset);
                match mime_type == "text/plain" {
                    true => plain.push(text),
                    false => html.push(text),
                }
            }
            pending.extend(items(part.get("parts")).into_iter().rev());
        }
        let body = match plain.is_empty() {
            true => html_to_text(&html.join("\n")),
            false => plain.join("\n\n"),
        };
        let text = tidy(&strip_quoted(&body));
        Ok((hub_contracts::memory::trimmed(&text).to_owned(), files))
    }

    async fn part_data(&self, message: &str, part: &JsValue) -> Result<Vec<u8>, Failed> {
        let body = part.get("body");
        if let Some(JsValue::String(data)) = body.and_then(|body| body.get("data")) {
            return Ok(decode(&data.to_string_lossy()));
        }
        let Some(id) = filled(body.and_then(|body| body.get("attachmentId"))) else {
            return Ok(Vec::new());
        };
        let url = format!(
            "{API}/messages/{}/attachments/{}",
            encode_component(message),
            encode_component(&to_text(id))
        );
        let attachment = self.mail(&url).await?;
        let data = given(attachment.get("data")).map(to_text);
        Ok(decode(&data.unwrap_or_default()))
    }

    async fn file(
        &self,
        message: &str,
        part: &JsValue,
        filename: &str,
        mime_type: &str,
    ) -> Result<MailFile, Failed> {
        let size = given(part.get("body").and_then(|body| body.get("size")));
        let size = size.map_or(0.0, |size| to_text(size).parse().unwrap_or(f64::NAN));
        let safe: String = filename
            .chars()
            .map(|char| match char {
                '/' | '\\' | '\0'..='\u{1f}' | '\u{7f}' => '_',
                char => char,
            })
            .collect();
        let (safe, redacted) = redact::file_name(&safe);
        let mut file = MailFile {
            redacted,
            filename: head(&safe, 255).to_string_lossy(),
            mime_type: mime_type.to_owned(),
            size,
            status: "skipped_format",
            data: None,
        };
        if redact::is_secret_file(filename) {
            file.status = "skipped_secret";
        } else if size > MAX_ATTACHMENT {
            file.status = "skipped_size";
        } else if mime_type == "application/pdf"
            || matches(&PDF_NAME, filename)
            || matches(&TEXT_ATTACHMENT, filename)
        {
            let content = match self.part_data(message, part).await {
                Ok(content) => content,
                // Gmail no longer has it: the mail is kept and says so.
                Err(failed) if failed.status == Some(404) => {
                    file.status = "skipped_missing";
                    return Ok(file);
                }
                Err(failed) => return Err(failed),
            };
            let detected = mime(&content, filename);
            if detected == "application/pdf" || detected == "text/plain" {
                file.mime_type = detected.to_owned();
                file.size = content.len() as f64;
                file.status = "imported";
                file.data = Some(content);
            }
        }
        Ok(file)
    }

    /// Imports an attachment as a document and returns its entity.
    async fn attachment(
        &self,
        mail: &str,
        file: &MailFile,
        mut content: Vec<u8>,
        (subject, from, occurred): (&str, Option<&Address>, &str),
    ) -> Result<Option<String>, Failed> {
        let text = file.mime_type == "text/plain";
        let mut redacted = 0;
        if text {
            let read = file_text(&content, &file.filename);
            let read = read.unwrap_or_else(|| String::from_utf8_lossy(&content).into_owned());
            let (clean, count) = redact::mail(&read);
            content = clean.into_bytes();
            redacted = count;
        }
        let digest = Sha256::digest(&content);
        let digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        let attachment = object([
            ("filename", js(file.filename.as_str())),
            ("mime_type", js(file.mime_type.as_str())),
            ("size", js(content.len())),
            ("sha256", js(digest.as_str())),
        ]);
        let sender = from.map(|from| match from.name.is_empty() {
            true => format!(" de {}", from.email),
            false => format!(" de {}", from.name),
        });
        let context = format!(
            "{}\nAdjunto del correo «{subject}»{}",
            file.filename,
            sender.unwrap_or_default()
        );
        let mut fragments = vec![object([
            ("text", js(context)),
            (
                "metadata",
                object([("attachment", attachment.clone()), ("annotation", js(true))]),
            ),
        ])];
        if text {
            let body = String::from_utf8_lossy(&content);
            for part in split_text(&body, FRAGMENT_UNITS) {
                let metadata = object([
                    ("attachment", attachment.clone()),
                    ("annotation", js(false)),
                    ("source_text", js(true)),
                ]);
                fragments.push(object([
                    ("text", JsValue::String(part.text)),
                    ("metadata", metadata),
                ]));
            }
        }
        let mut input = self.source();
        input.set("external_id", format!("gmail:attachment:{digest}"));
        input.set("kind", "document");
        input.set("title", file.filename.as_str());
        input.set("occurred_at", occurred);
        input.put("fragments".into(), JsValue::Array(fragments));
        // Text later read from a PDF goes through the same redaction.
        let metadata = object([
            ("attachment", attachment.clone()),
            ("channel", js("gmail")),
            ("redact_secrets", js(true)),
            ("redacted_secrets", js(redacted)),
        ]);
        input.put("metadata".into(), metadata);
        let mut original = Data::default();
        original.set("format", "agenthub-file-v1");
        original.assign(&attachment);
        original.set("data_base64", STANDARD.encode(&content));
        input.put("original".into(), original.into_value());
        self.keep_attachment(input, mail).await
    }
}

/// The setting with the mails of a source that were left out.
pub(crate) fn omitted_key(connector: &str) -> String {
    format!("gmail_omitted:{connector}")
}
