//! What needs the owner: the cases, their drafts and the reply that is sent once.

use std::sync::{Arc, LazyLock};

use hub_contracts::ContractError;
use hub_js::{JsValue, iso_string, locale_compare, parse_date};
use hub_store::{Param, Transaction};
use regress::Regex;
use serde_json::Value;

use super::cases::{present_case, recent_contract, recent_jira};
use super::jira::{LiveEvidence, Status};
use super::model::{ASSISTANT_INSTRUCTION, AgentModel, Expected, Turn, citation_ids, shareable};
use super::signal::{Kind, Signal, string, strings};
use super::slack::{Channel, SlackRead, digest};
use super::trimmed;
use crate::cancel::Cancel;
use crate::data::{Data, head, js, list, new_id, object, to_text, truthy};
use crate::error::{Error, Result};
use crate::module::Reply;
use crate::sql::{exists, json, one, text, write};
use crate::store::Store;

const SAME_CASE: &str = "El hilo o su contexto cambió. Volvé a abrir la sugerencia.";
const NO_CASE: &str = "El asunto no existe";
const HOUR: i64 = 3_600_000;
const QUERY_UNITS: usize = 5000;

/// What a lookup leaves out: the thread and the case the question comes from.
#[derive(Clone, Debug, Default)]
pub struct Exclude {
    pub channel: Option<String>,
    pub root: Option<String>,
    pub key: Option<String>,
    pub jira: bool,
}

/// What the attention and the work of a project read from the rest of the assistants.
pub trait Desk: Send + Sync {
    /// Evidence of the project memory about a text.
    fn lookup<'a>(
        &'a self,
        project: &'a str,
        query: &'a str,
        exclude: Exclude,
    ) -> Reply<'a, Vec<JsValue>, Error>;
    /// The Slack channel of one watch of the profile.
    fn channel<'a>(
        &'a self,
        project: &'a str,
        watch: &'a Value,
        cancel: &'a Cancel,
    ) -> Reply<'a, Box<dyn Channel>, Error>;
    /// Whether the profile is still the one of `version`.
    fn current<'a>(&'a self, project: &'a str, version: f64) -> Reply<'a, bool, Error>;
    /// What Jira says now about a case (`{kind, source, title, source_key}`, or null) and a question.
    fn live_evidence<'a>(
        &'a self,
        project: &'a str,
        case: &'a JsValue,
        question: &'a str,
        cancel: &'a Cancel,
    ) -> Reply<'a, LiveEvidence, Error>;
    fn jira_enabled(&self) -> bool;
    fn contract_evidence<'a>(&'a self, project: &'a str) -> Reply<'a, Vec<JsValue>, Error>;
    fn contracts_enabled(&self) -> bool;
    /// What was finished and what is coming in a project with contracts.
    fn activities<'a>(&'a self, project: &'a str) -> Reply<'a, Vec<JsValue>, Error>;
}

/// The watch of the profile that covers a Slack case.
pub fn watcher<'a>(profile: &'a Value, case: &JsValue) -> Option<&'a Value> {
    let source = Data::new(case.get("source"));
    profile["slack"].as_array()?.iter().find(|watch| {
        ["connector_id", "channel", "team", "owner"]
            .iter()
            .all(|key| source.string(key).as_deref() == watch[*key].as_str())
    })
}

fn pattern(source: &'static str, flags: &str) -> Option<Regex> {
    Regex::with_flags(source, flags).ok()
}

fn matches(regex: &LazyLock<Option<Regex>>, text: &str) -> bool {
    regex.as_ref().is_some_and(|r| r.find(text).is_some())
}

/// A whole message that only asks to send the reviewed draft.
pub fn accepts(message: &str) -> bool {
    static PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        pattern(
            r"^(?:aceptar|mandalo|envialo|enviálo|enviar|send it|approve)[.!]?$",
            "iu",
        )
    });
    matches(&PATTERN, message)
}

/// Thanks and greetings, which need no source to be answered.
fn is_simple(message: &str) -> bool {
    static PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
        pattern(
            r"^(?:<@[\w]+>[\s,:]*)?(?:hola|buen día|buenas|gracias|muchas gracias|thank you|thanks|recibido|perfecto)[\s!¡.,🙂👍]*$",
            "iu",
        )
    });
    matches(&PATTERN, message)
}

fn asks_state(query: &str) -> bool {
    static STATE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        pattern(
            r"\b(estado|status|sigue|abiert[oa]|cerrad[oa]|asignad[oa]|vencimiento|bloquead[oa]|existe|vence|due|closed|open)\b",
            "i",
        )
    });
    static TICKET: LazyLock<Option<Regex>> = LazyLock::new(|| {
        pattern(
            r"\b(?:[A-Z][A-Z0-9_]*-\d+|jira|tickets?|issues?|tareas?)\b",
            "i",
        )
    });
    matches(&STATE, query) && matches(&TICKET, query)
}

fn refused(status: u16, message: &str) -> Error {
    ContractError::new(status, message).into()
}

fn require(holds: bool, status: u16, message: &str) -> Result<()> {
    if holds {
        Ok(())
    } else {
        Err(refused(status, message))
    }
}

fn going(cancel: &Cancel) -> Result<()> {
    require(!cancel.is_cancelled(), 500, "This operation was aborted")
}

fn part(value: &JsValue, key: &str) -> Option<String> {
    crate::data::string(value.get(key))
}

fn number(value: &JsValue, key: &str) -> f64 {
    match value.get(key) {
        Some(JsValue::Number(n)) => *n,
        _ => f64::NAN,
    }
}

fn held(value: &JsValue, key: &str) -> bool {
    truthy(value.get(key))
}

/// The hash of a set of evidence, whatever order it arrived in.
pub fn evidence_hash(evidence: &[JsValue]) -> String {
    let mut sorted = evidence.to_vec();
    let id = |e: &JsValue| part(e, "id").unwrap_or_default();
    sorted.sort_by(|a, b| locale_compare(&id(a), &id(b)));
    digest(&JsValue::Array(sorted))
}

fn context_hash(evidence: &[JsValue], jira: Option<&LiveEvidence>) -> String {
    let hash = evidence_hash(evidence);
    match jira.filter(|jira| jira.status != Status::NotApplicable) {
        Some(jira) => {
            let remote = jira.remote.map_or(JsValue::Null, JsValue::Bool);
            digest(&JsValue::Array(vec![
                string(jira.status.name()),
                string(&jira.detail),
                remote,
                string(&hash),
            ]))
        }
        None => hash,
    }
}

/// One observation of a source.
pub struct Observation<'a> {
    pub project: &'a str,
    /// A parsed profile and the version it was read at.
    pub profile: &'a Value,
    pub version: f64,
    pub signal: &'a Signal,
    /// The Slack thread the signal comes from.
    pub thread: Option<&'a SlackRead>,
    pub instruction: Option<&'a str>,
    /// Records the case without asking the model yet.
    pub defer: bool,
    /// The revision the case must still be open at.
    pub expected: Option<f64>,
}

/// What the model adds to a case.
struct Judged {
    evidence: Vec<JsValue>,
    context_hash: String,
    used_memory: bool,
    reason: String,
    score: f64,
    draft: Option<String>,
    retry: bool,
    relevant: bool,
}

struct Asked<'a> {
    observation: &'a Observation<'a>,
    live: Option<&'a LiveEvidence>,
    query: &'a str,
    watch: &'a Value,
    remote: bool,
    exclude: Exclude,
}

pub struct Attention {
    store: Store,
    model: Arc<dyn AgentModel>,
    desk: Arc<dyn Desk>,
}

impl Attention {
    pub fn new(store: Store, model: Arc<dyn AgentModel>, desk: Arc<dyn Desk>) -> Self {
        Self { store, model, desk }
    }

    fn now(&self) -> i64 {
        self.store.context.clock.now_ms()
    }

    fn iso(&self, at: i64) -> Result<String> {
        iso_string(at).ok_or_else(|| ContractError::internal().into())
    }

    async fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        write(&self.store.context.db, work).await
    }

    async fn change(&self, query: &'static str, params: Vec<Param>) -> Result<()> {
        self.write(move |sql| Ok(sql.query(query, &params).map(drop)?))
            .await
    }

    async fn row(&self, query: String, params: Vec<Param>) -> Result<Option<JsValue>> {
        self.write(move |sql| {
            let row = one(sql, &query, &params)?;
            row.map(|row| json(&row)).transpose()
        })
        .await
    }

    pub async fn get(&self, id: &str) -> Result<JsValue> {
        let query = format!(
            "SELECT c.*,($3=1 AND CASE WHEN kind='contract' THEN {} ELSE {} END) AS current_source FROM assistant_cases c WHERE c.id=$1",
            recent_contract("$2", "c"),
            recent_jira("$2", "c")
        );
        let now = self.iso(self.now())?;
        let params = vec![id.into(), now.into(), self.desk.jira_enabled().into()];
        let row = self.row(query, params).await?;
        row.map(present_case).ok_or_else(|| refused(404, NO_CASE))
    }

    /// Owner dismissal. The case leaves the inbox and its pending work stops; `observe` reopens it
    /// once the source produces a different fingerprint. The draft is kept for `restore`.
    pub async fn dismiss(&self, ids: Vec<String>) -> Result<Vec<String>> {
        self.write(move |sql| {
            let rows = sql.query(
                "UPDATE assistant_cases SET state='closed',revision=revision+1,source=json_set(source,'$.owner_dismissed',1),updated_at=now()
        WHERE id IN (SELECT value FROM json_each($1)) AND state='open' RETURNING id",
                &[list(&ids)],
            )?;
            let closed: Vec<String> = rows.iter().map(|r| text(r, "id")).collect();
            sql.query(
                "UPDATE assistant_work SET scope=json_set(scope,'$.dismissed',state),state='cancelled',lease_pid=NULL,updated_at=now()
        WHERE case_id IN (SELECT value FROM json_each($1)) AND state IN ('queued','blocked','paused')",
                &[list(&closed)],
            )?;
            Ok(closed)
        })
        .await
    }

    pub async fn restore(&self, ids: Vec<String>) -> Result<Vec<String>> {
        let query = format!(
            "UPDATE assistant_cases AS c SET state='open',revision=revision+1,source=json_remove(source,'$.owner_dismissed'),updated_at=now()
        WHERE id IN (SELECT value FROM json_each($1)) AND state='closed' AND source->>'owner_dismissed'=1
        AND (kind<>'jira' OR ($2=1 AND {}))
        AND (kind<>'contract' OR ($2=1 AND {}))
        AND project_id NOT IN (SELECT project_id FROM archived_projects) RETURNING id",
            recent_jira("$3", "c"),
            recent_contract("$3", "c")
        );
        let now = self.iso(self.now())?;
        let jira = self.desk.jira_enabled();
        self.write(move |sql| {
            let rows = sql.query(&query, &[list(&ids), jira.into(), now.into()])?;
            let open: Vec<String> = rows.iter().map(|r| text(r, "id")).collect();
            sql.query(
                "UPDATE assistant_work SET state=scope->>'dismissed',updated_at=now(),
        scope=json_set(json_remove(scope,'$.dismissed'),'$.version',(SELECT version FROM assistant_profiles p WHERE p.project_id=assistant_work.project_id))
        WHERE case_id IN (SELECT value FROM json_each($1)) AND state='cancelled' AND scope->>'dismissed' IS NOT NULL",
                &[list(&open)],
            )?;
            Ok(open)
        })
        .await
    }

    /// Marks as uncertain what a process that no longer exists was sending.
    pub async fn recover(&self) -> Result<()> {
        self.write(|sql| {
            let query = "SELECT DISTINCT sender_pid FROM assistant_cases WHERE state='sending'";
            for row in sql.query(query, &[])? {
                let row = json(&row)?;
                let pid = row.get("sender_pid").cloned().unwrap_or(JsValue::Null);
                if super::abandoned_at_startup(&pid) {
                    let pid = match pid {
                        JsValue::Number(n) => Param::Number(n),
                        _ => Param::Null,
                    };
                    sql.query(
                        "UPDATE assistant_cases SET state='uncertain',draft=NULL,revision=revision+1,updated_at=now() WHERE state='sending' AND sender_pid IS $1",
                        &[pid],
                    )?;
                }
            }
            Ok(())
        })
        .await
    }

    /// Recent messages of the owner in a channel, as examples of tone.
    async fn style(&self, project: &str, watch: &Value) -> Result<Vec<String>> {
        let word = |key: &str| Param::from(watch[key].as_str().unwrap_or_default());
        let params = [
            project.into(),
            word("connector_id"),
            word("channel"),
            word("owner"),
        ];
        self.write(move |sql| {
            let rows = sql.query(
                "SELECT substr(f.text,1,300) AS text FROM fragments f JOIN sources s ON s.current_version_id=f.version_id
      JOIN entities e ON s.entity_id=e.id JOIN fragment_projects fp ON fp.fragment_id=f.id
      WHERE fp.project_id=$1 AND s.provider='slack' AND s.connector_id=$2 AND s.status='active' AND e.data->>'channel'=$3 AND f.metadata->>'speaker_label'=$4
      AND COALESCE(e.data->>'remote_processing',1) NOT IN (0,'false') AND NOT EXISTS (SELECT 1 FROM fragment_projects other
      JOIN entities proj ON proj.id=other.project_id WHERE other.fragment_id=f.id AND proj.data->>'remote_processing' IN (0,'false'))
      ORDER BY f.start_time DESC LIMIT 6",
                &params,
            )?;
            Ok(rows.iter().map(|r| text(r, "text")).collect())
        })
        .await
    }

    async fn saved(&self, project: &str, key: &str) -> Result<Option<JsValue>> {
        let query = "SELECT * FROM assistant_cases WHERE project_id=$1 AND source_key=$2";
        self.row(query.to_owned(), vec![project.into(), key.into()])
            .await
    }

    /// Closes what the thread shows as answered, and records a send it confirms.
    pub async fn settle(
        &self,
        project: &str,
        watch: &Value,
        root: &str,
        thread: &SlackRead,
    ) -> Result<()> {
        let word = |key: &str| watch[key].as_str().unwrap_or_default();
        let key = ["slack", word("team"), word("channel"), root].join("/");
        let Some(row) = self.saved(project, &key).await? else {
            return Ok(());
        };
        let sent = part(&row, "send_id").filter(|id| !id.is_empty());
        if let Some(sent) = sent
            && let Some(receipt) = thread
                .messages
                .iter()
                .find(|m| part(m, "client_msg_id").as_deref() == Some(sent.as_str()))
            && !held(&row, "receipt")
        {
            let ts = part(receipt, "ts").unwrap_or_default();
            let said = part(receipt, "text").unwrap_or_default();
            self.confirmed(&row, &sent, &ts, &said).await?;
        }
        if thread.handled || thread.signal.is_none() {
            let id = part(&row, "id").unwrap_or_default();
            let revision = Param::Number(number(&row, "revision"));
            self.change(
                "UPDATE assistant_cases SET state='handled',draft=NULL,revision=revision+1,updated_at=now()
        WHERE id=$1 AND state='open' AND revision=$2",
                vec![id.into(), revision],
            )
            .await?;
        }
        Ok(())
    }

    fn shared_jira<'a>(
        &'a self,
        project: &'a str,
        case: &'a JsValue,
        query: &'a str,
        cancel: &'a Cancel,
    ) -> Reply<'a, LiveEvidence, Error> {
        Box::pin(async move {
            let mut live = self
                .desk
                .live_evidence(project, case, query, cancel)
                .await?;
            live.evidence = shareable(self.model.as_ref(), live.evidence).await?;
            Ok(live)
        })
    }

    /// Whether nothing about the channel or the thread forbids an external model.
    pub async fn permits_remote(&self, source: &Data) -> Result<bool> {
        let word = |key: &str| source.string(key).map_or(Param::Null, Param::from);
        let params = [word("connector_id"), word("channel"), word("root")];
        self.write(move |sql| {
            let restricted = exists(
                sql,
                "SELECT 1 FROM connectors c WHERE c.id=$1 AND (c.config->>'remote_processing' IN (0,'false') OR
      EXISTS(SELECT 1 FROM entities e JOIN sources s ON s.entity_id=e.id WHERE s.connector_id=c.id AND e.data->>'channel'=$2
      AND e.data->>'thread_ts'=$3 AND e.data->>'remote_processing' IN (0,'false')) OR
      EXISTS(SELECT 1 FROM json_each(c.project_ids) cp JOIN entities p ON p.id=cp.value WHERE p.data->>'remote_processing' IN (0,'false')))",
                &params,
            )?;
            Ok(!restricted)
        })
        .await
    }

    async fn recall(&self, asked: &Asked<'_>) -> Result<Vec<JsValue>> {
        let observation = asked.observation;
        let hits = self
            .desk
            .lookup(observation.project, asked.query, asked.exclude.clone())
            .await?;
        if observation.signal.kind == Kind::Slack {
            shareable(self.model.as_ref(), hits).await
        } else {
            Ok(hits)
        }
    }

    /// Asks the model, and once more with the memory when the first answer is not supported.
    async fn judge(&self, asked: &Asked<'_>, judged: &mut Judged, cancel: &Cancel) -> Result<()> {
        let observation = asked.observation;
        let (signal, live) = (observation.signal, asked.live);
        let examples = self.style(observation.project, asked.watch).await?;
        let instruction = observation.instruction.filter(|i| !i.is_empty());
        let assess = |evidence: Vec<JsValue>| {
            let mut input = vec![("message", string(&signal.text))];
            if let Some(live) = live.filter(|live| live.status != Status::NotApplicable) {
                let cited = live.evidence.iter().filter_map(|e| e.get("id").cloned());
                let jira = object([
                    ("status", string(live.status.name())),
                    ("detail", string(&live.detail)),
                    ("citations", JsValue::Array(cited.collect())),
                ]);
                input.push(("jira", jira));
            }
            if let Some(thread) = observation.thread {
                let skipped = thread.messages.len().saturating_sub(8);
                let said = thread.messages.iter().skip(skipped).map(|m| {
                    let mut entries = Vec::new();
                    if let Some(user) = m.get("user") {
                        entries.push(("speaker".into(), user.clone()));
                    }
                    if let Some(said) = part(m, "text") {
                        entries.push(("text".into(), JsValue::String(head(&said, 600))));
                    }
                    JsValue::Object(entries)
                });
                input.push(("thread", JsValue::Array(said.collect())));
            }
            let profile = observation.profile;
            input.extend([
                ("evidence", JsValue::Array(evidence.clone())),
                ("style", js(profile["style"].clone())),
                ("owner", js(asked.watch["owner"].clone())),
                ("examples", strings(&examples)),
                ("instruction", instruction.map_or(JsValue::Null, string)),
            ]);
            let remote = asked.remote && evidence.iter().all(|e| held(e, "remote"));
            let input = input
                .into_iter()
                .map(|(name, value)| (name.into(), value))
                .collect();
            Turn {
                role: "secretary",
                project: observation.project,
                profile,
                prompt: ASSISTANT_INSTRUCTION,
                input: JsValue::Object(input),
                expected: Expected::Assessment {
                    citations: citation_ids(&evidence),
                },
                remote_allowed: remote,
                owner: instruction.is_some(),
                conversation: None,
                team: true,
                worktree: None,
            }
        };
        let contextual = !is_simple(&signal.text);
        let cites = |answer: &JsValue| -> Vec<String> {
            match answer.get("citations") {
                Some(JsValue::Array(items)) => items.iter().map(to_text).collect(),
                _ => Vec::new(),
            }
        };
        let ids = |evidence: &[JsValue]| citation_ids(evidence);
        let supported = |answer: &JsValue, evidence: &[JsValue]| {
            let known = ids(evidence);
            let cited = cites(answer);
            part(answer, "status").as_deref() == Some("supported")
                && cited.iter().all(|id| known.contains(id))
                && (!contextual || !cited.is_empty())
        };
        let mut answer = self
            .model
            .run(assess(judged.evidence.clone()), cancel)
            .await?;
        if !judged.used_memory && !supported(&answer, &judged.evidence) {
            let additional = self.recall(asked).await?;
            judged.used_memory = true;
            if !additional.is_empty() {
                judged.evidence.extend(additional);
                judged.context_hash = context_hash(&judged.evidence, live);
                answer = self
                    .model
                    .run(assess(judged.evidence.clone()), cancel)
                    .await?;
            }
        }
        let asks = asks_state(asked.query);
        let unverified = live
            .filter(|live| asks && (live.evidence.is_empty() || live.status != Status::Verified));
        let cited = cites(&answer);
        let current = !asks
            || live.is_none_or(|live| {
                let known = ids(&live.evidence);
                live.evidence.is_empty() || cited.iter().any(|id| known.contains(id))
            });
        judged.relevant = signal.source.truthy("mention") || held(&answer, "relevant");
        judged.score = signal.score.max(number(&answer, "urgency"));
        let explanation = part(&answer, "explanation").unwrap_or_default();
        let said = unverified.map_or(explanation.as_str(), |live| live.detail.as_str());
        judged.reason.push_str(". ");
        judged.reason.push_str(said);
        if supported(&answer, &judged.evidence) && current && unverified.is_none() {
            let draft = part(&answer, "draft").unwrap_or_default();
            judged.draft = Some(trimmed(&draft).to_owned()).filter(|d| !d.is_empty());
        }
        if part(&answer, "status").as_deref() == Some("supported") && judged.draft.is_none() {
            judged
                .reason
                .push_str(". Falta una fuente vigente que respalde la respuesta.");
        }
        Ok(())
    }

    /// Creates or updates the case of a signal; nothing when there is nothing new to say.
    pub fn observe<'a>(
        &'a self,
        observation: Observation<'a>,
        cancel: &'a Cancel,
    ) -> Reply<'a, Option<JsValue>, Error> {
        Box::pin(async move {
            let Observation {
                project,
                profile,
                version,
                signal,
                thread,
                defer,
                expected,
                ..
            } = observation;
            let instruction = observation.instruction.filter(|i| !i.is_empty());
            let existing = self.saved(project, &signal.key).await?;
            if let Some(expected) = expected {
                let holds = existing.as_ref().is_some_and(|row| {
                    number(row, "revision") == expected
                        && part(row, "state").as_deref() == Some("open")
                });
                require(holds, 409, SAME_CASE)?;
            }
            let slack = signal.kind == Kind::Slack;
            let state = existing.as_ref().and_then(|row| part(row, "state"));
            let state = state.as_deref();
            if matches!(state, Some("sending" | "uncertain")) {
                return Ok(None);
            }
            let before = Data::new(existing.as_ref().and_then(|row| row.get("source")));
            if state == Some("sent") && slack {
                let stamp = |data: &Data| {
                    let ts = data.string("ts").and_then(|ts| ts.parse::<f64>().ok());
                    ts.unwrap_or(f64::NAN)
                };
                if stamp(&before) >= stamp(&signal.source) {
                    return Ok(None);
                }
            }
            let same = existing.as_ref().is_some_and(|row| {
                part(row, "fingerprint").as_deref() == Some(signal.fingerprint.as_str())
                    && before.string("jira_verification").as_deref() != Some("out_of_scope")
            });
            if same && state != Some("open") && !before.truthy("dismissed") {
                return Ok(None);
            }
            if !slack && same && state == Some("open") && !before.truthy("refresh") {
                return Ok(None);
            }
            let now = self.now();
            let after = if slack {
                let at = parse_date(&signal.at).ok_or_else(ContractError::internal)?;
                let delay = profile["delay_minutes"].as_f64().unwrap_or_default();
                at.saturating_add((delay * 60_000.0) as i64)
            } else {
                now
            };
            if now < after && existing.is_none() {
                return Ok(None);
            }
            let asked_text = match thread.filter(|_| slack) {
                Some(thread) => {
                    let ts = signal.source.string("ts");
                    let others: Vec<&JsValue> = thread
                        .messages
                        .iter()
                        .filter(|m| part(m, "ts") != ts)
                        .collect();
                    let recent = others.iter().rev().take(4);
                    let mut said = vec![signal.text.clone()];
                    said.extend(recent.map(|m| part(m, "text").unwrap_or_default()));
                    head(&said.join("\n"), QUERY_UNITS).to_string_lossy()
                }
                None => signal.text.clone(),
            };
            let query = match instruction {
                Some(instruction) => format!("{asked_text}\n{instruction}"),
                None => asked_text,
            };
            let live = if slack {
                let mut case = signal.to_js();
                if let JsValue::Object(entries) = &mut case {
                    entries.push(("source_key".into(), string(&signal.key)));
                }
                Some(self.shared_jira(project, &case, &query, cancel).await?)
            } else {
                None
            };
            let live = live.as_ref();
            let jira_hash = live.map(|live| context_hash(&live.evidence, Some(live)));
            let exclude = Exclude {
                channel: signal.source.string("channel"),
                root: signal.source.string("root"),
                key: Some(signal.key.clone()),
                jira: true,
            };
            let observation = Observation {
                instruction,
                ..observation
            };
            let mut asked = Asked {
                observation: &observation,
                live,
                query: &query,
                watch: &Value::Null,
                remote: false,
                exclude,
            };
            let used_memory = signal.kind != Kind::Jira
                && (live.is_none_or(|live| live.evidence.is_empty())
                    || (existing.as_ref().is_some_and(|row| {
                        part(row, "fingerprint").as_deref() == Some(signal.fingerprint.as_str())
                    }) && before.string("jira_hash") == jira_hash
                        && before.value().get("used_memory") == Some(&JsValue::Bool(true))));
            let contracts = if slack {
                let found = self.desk.contract_evidence(project).await?;
                shareable(self.model.as_ref(), found).await?
            } else {
                Vec::new()
            };
            let mut evidence = signal
                .evidence
                .clone()
                .or_else(|| live.map(|live| live.evidence.clone()))
                .unwrap_or_default();
            evidence.extend(contracts);
            if used_memory {
                evidence.extend(self.recall(&asked).await?);
            }
            let hash = context_hash(&evidence, live);
            let unchanged = same && before.string("context_hash").as_deref() == Some(hash.as_str());
            if unchanged
                && instruction.is_none()
                && !(before.truthy("deferred") && !defer)
                && (!before.truthy("retry") || {
                    let updated = existing.as_ref().and_then(|row| part(row, "updated_at"));
                    let updated = updated.as_deref().and_then(parse_date);
                    updated.is_some_and(|updated| now - updated < HOUR)
                })
            {
                return Ok(None);
            }
            let mut judged = Judged {
                evidence,
                context_hash: hash,
                used_memory,
                reason: signal.reasons.join(". "),
                score: signal.score,
                draft: None,
                retry: false,
                relevant: true,
            };
            let remote = if slack {
                live.is_none_or(|live| live.remote != Some(false))
                    && self.permits_remote(&signal.source).await?
            } else {
                judged.evidence.iter().all(|e| held(e, "remote"))
            };
            if slack && !defer {
                let watched = |watch: &&Value| {
                    ["connector_id", "channel"]
                        .iter()
                        .all(|key| signal.source.string(key).as_deref() == watch[*key].as_str())
                };
                let watch = profile["slack"]
                    .as_array()
                    .and_then(|watches| watches.iter().find(watched))
                    .ok_or_else(|| refused(409, "Canal fuera del perfil"))?;
                let asked_directly =
                    signal.source.truthy("mention") || signal.source.truthy("question");
                if !asked_directly && judged.evidence.is_empty() {
                    return Ok(None);
                }
                asked.watch = watch;
                asked.remote = remote;
                if let Err(error) = self.judge(&asked, &mut judged, cancel).await {
                    going(cancel)?;
                    judged.retry = true;
                    judged.relevant = signal.source.truthy("mention")
                        || (signal.source.truthy("question")
                            && (signal.score >= 6.0 || !judged.evidence.is_empty()));
                    judged.reason.push_str(&format!(". {error}"));
                }
            }
            going(cancel)?;
            let current = self.desk.current(project, version).await?;
            require(current, 409, "El perfil cambió")?;

            let mut source = signal.source.clone();
            source.put("text".into(), string(&signal.text));
            source.put("at".into(), string(&signal.at));
            source.put("query".into(), string(&query));
            source.put("context_hash".into(), string(&judged.context_hash));
            match &jira_hash {
                Some(hash) => source.put("jira_hash".into(), string(hash)),
                None => drop(source.remove("jira_hash")),
            }
            for (name, value) in [
                ("used_memory", judged.used_memory),
                ("retry", judged.retry),
                ("deferred", defer),
                ("remote", remote),
                ("dismissed", !judged.relevant),
            ] {
                source.put(name.into(), JsValue::Bool(value));
            }
            let revision = existing.as_ref().map_or(0.0, |row| number(row, "revision"));
            let evidence = JsValue::Array(judged.evidence);
            let draft = judged.draft.clone().map_or(Param::Null, Param::from);
            let params = vec![
                project.into(),
                signal.key.as_str().into(),
                signal.kind.name().into(),
                signal.title.as_str().into(),
                Param::Number(judged.score),
                judged.reason.as_str().into(),
                if judged.relevant { "open" } else { "closed" }.into(),
                Param::Json(source.into_value()),
                Param::Json(evidence.clone()),
                signal.fingerprint.as_str().into(),
                draft,
                self.iso(after)?.into(),
                self.iso(self.now())?.into(),
                new_id().into(),
                Param::Number(revision),
                Param::Number(version),
            ];
            let message = (judged.relevant && slack && !defer && instruction.is_none()).then(
                || match &judged.draft {
                    Some(draft) => format!("{}\n\n{draft}", judged.reason),
                    None => judged.reason.clone(),
                },
            );
            let project = project.to_owned();
            self.write(move |sql| {
            let row = one(
                sql,
                "INSERT INTO assistant_cases(project_id,source_key,kind,title,score,reason,state,source,evidence,fingerprint,draft,notify_after,updated_at,id)
      SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14 WHERE EXISTS(SELECT 1 FROM assistant_profiles WHERE project_id=$1 AND version=$16 AND config->>'active'=1)
      ON CONFLICT(project_id,source_key) DO UPDATE SET title=excluded.title,score=excluded.score,reason=excluded.reason,state=excluded.state,
      source=excluded.source,evidence=excluded.evidence,fingerprint=excluded.fingerprint,draft=excluded.draft,notify_after=excluded.notify_after,
      revision=assistant_cases.revision+1,send_id=NULL,receipt=NULL,updated_at=excluded.updated_at
      WHERE assistant_cases.revision=$15 AND assistant_cases.state NOT IN ('sending','uncertain') RETURNING *",
                &params,
            )?;
            let Some(row) = row else {
                return Ok(None);
            };
            if let Some(body) = message {
                sql.query(
                    "INSERT INTO assistant_messages(project_id,case_id,role,body,evidence,created_at) VALUES($1,$2,'secretary',$3,$4,now())",
                    &[
                        project.into(),
                        text(&row, "id").into(),
                        body.into(),
                        Param::Json(evidence),
                    ],
                )?;
            }
            Ok(Some(json(&row)?))
        })
        .await
        })
    }

    /// The channel and the thread of a case as they are now.
    pub async fn live(
        &self,
        case: &JsValue,
        profile: &Value,
        cancel: &Cancel,
    ) -> Result<(Box<dyn Channel>, SlackRead)> {
        let watch = watcher(profile, case)
            .filter(|_| part(case, "kind").as_deref() == Some("slack"))
            .ok_or_else(|| refused(409, "El canal ya no está en el perfil"))?;
        let project = part(case, "project_id").unwrap_or_default();
        let root = Data::new(case.get("source"))
            .string("root")
            .unwrap_or_default();
        let mut channel = self.desk.channel(&project, watch, cancel).await?;
        let thread = channel.thread(&root, true).await?;
        self.settle(&project, watch, &root, &thread).await?;
        Ok((channel, thread))
    }

    async fn confirmed(
        &self,
        case: &JsValue,
        request: &str,
        receipt: &str,
        said: &str,
    ) -> Result<()> {
        let word = |key: &str| part(case, key).unwrap_or_default();
        let (id, project) = (word("id"), word("project_id"));
        let channel = Data::new(case.get("source"))
            .some("channel")
            .map(to_text)
            .unwrap_or_else(|| "undefined".to_owned());
        let body = format!("Enviado a Slack · {channel}\n{said}");
        let (request, receipt) = (request.to_owned(), receipt.to_owned());
        self.write(move |sql| {
            let matched = exists(
                sql,
                "UPDATE assistant_cases SET state='sent',receipt=$2,draft=NULL,revision=revision+1,updated_at=now() WHERE id=$1 AND send_id=$3 AND receipt IS NULL RETURNING id",
                &[id.as_str().into(), receipt.into(), request.into()],
            )?;
            if matched {
                sql.query(
                    "INSERT INTO assistant_messages(project_id,case_id,role,body,evidence,created_at) VALUES($1,$2,'secretary',$3,'[]',now())",
                    &[project.into(), id.into(), body.into()],
                )?;
            }
            Ok(())
        })
        .await
    }

    /// Sends the reviewed draft once, if neither the thread nor its sources changed.
    pub async fn approve(
        &self,
        id: &str,
        revision: f64,
        profile: &Value,
        version: f64,
        cancel: &Cancel,
    ) -> Result<JsValue> {
        let row = self.get(id).await?;
        let source = Data::new(row.get("source"));
        let state = part(&row, "state");
        if state.as_deref() == Some("sent")
            && held(&row, "receipt")
            && source.value().get("approved_revision") == Some(&JsValue::Number(revision))
        {
            return Ok(row);
        }
        let ready = state.as_deref() == Some("open")
            && number(&row, "revision") == revision
            && held(&row, "draft");
        require(ready, 409, SAME_CASE)?;
        let (mut channel, thread) = self.live(&row, profile, cancel).await?;
        let project = part(&row, "project_id").unwrap_or_default();
        let query = source
            .some("query")
            .map(to_text)
            .or_else(|| part(&row, "title"))
            .unwrap_or_default();
        let live = self.shared_jira(&project, &row, &query, cancel).await?;
        let mut evidence = live.evidence.clone();
        let contracts = self.desk.contract_evidence(&project).await?;
        evidence.extend(shareable(self.model.as_ref(), contracts).await?);
        if source.value().get("used_memory") != Some(&JsValue::Bool(false))
            || live.evidence.is_empty()
        {
            let exclude = Exclude {
                channel: source.string("channel"),
                root: source.string("root"),
                key: part(&row, "source_key"),
                jira: true,
            };
            let found = self.desk.lookup(&project, &query, exclude).await?;
            evidence.extend(shareable(self.model.as_ref(), found).await?);
        }
        let unchanged = thread.signal.is_some()
            && part(&row, "fingerprint").as_deref() == Some(thread.fingerprint.as_str())
            && source.string("context_hash") == Some(context_hash(&evidence, Some(&live)));
        if !unchanged {
            self.change(
                "UPDATE assistant_cases SET draft=NULL,revision=revision+1,source=json_set(source,'$.context_hash',''),updated_at=now() WHERE id=$1 AND state='open' AND revision=$2",
                vec![id.into(), Param::Number(revision)],
            )
            .await?;
            return Err(refused(409, SAME_CASE));
        }
        let request = new_id();
        let current = self.desk.current(&project, version).await?;
        require(current, 409, "Perfil pausado")?;
        let claim = vec![
            id.into(),
            Param::Number(revision),
            request.as_str().into(),
            project.as_str().into(),
            Param::Number(version),
            Param::Number(f64::from(std::process::id())),
        ];
        let claimed = self
            .row(
                "UPDATE assistant_cases SET state='sending',send_id=$3,sender_pid=$6,source=json_set(source,'$.approved_revision',$2,'$.approved_text',draft),updated_at=now()
      WHERE id=$1 AND revision=$2 AND state='open' AND EXISTS(SELECT 1 FROM assistant_profiles WHERE project_id=$4 AND version=$5 AND config->>'active'=1) RETURNING id"
                    .to_owned(),
                claim,
            )
            .await?;
        require(claimed.is_some(), 409, SAME_CASE)?;
        let draft = part(&row, "draft").unwrap_or_default();
        let root = source.string("root").unwrap_or_default();
        let sent = async {
            going(cancel)?;
            let receipt = channel.send(&root, &draft, &request).await?;
            self.confirmed(&row, &request, &receipt, &draft).await
        }
        .await;
        match sent {
            Ok(()) => self.get(id).await,
            Err(Error::Refused(error)) if error.code.as_deref() == Some("slack_rejected") => {
                let reason = format!(
                    "{}. {}",
                    part(&row, "reason").unwrap_or_default(),
                    error.message
                );
                self.change(
                    "UPDATE assistant_cases SET state='open',reason=$3,send_id=NULL,sender_pid=NULL,revision=revision+1,updated_at=now() WHERE id=$1 AND send_id=$2 AND receipt IS NULL",
                    vec![id.into(), request.into(), reason.into()],
                )
                .await?;
                Err(Error::Refused(error))
            }
            Err(error) => {
                self.change(
                    "UPDATE assistant_cases SET state='uncertain',draft=NULL,revision=revision+1,updated_at=now() WHERE id=$1 AND send_id=$2 AND receipt IS NULL",
                    vec![id.into(), request.into()],
                )
                .await?;
                Err(error)
            }
        }
    }
}
