//! Whose voice is each one of a transcript without an email: a model picks among the people the
//! sources already name, and the person confirms what is not certain.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use hub_contracts::schema::{Schema, array, object, one_of, string as text_schema};
use hub_js::{JsValue, locale_compare, lower};
use hub_store::{Param, Row, Transaction};
use regress::Regex;
use serde_json::Value;

use crate::ai::Usage;
use crate::data::{Data, hash, head, js, list, new_id, object as value, string};
use crate::error::{Error, Result};
use crate::module::JobFailure;
use crate::projects::entities::{Entity, find, note, require_entity};
use crate::projects::processing::{
    Source, Work, add_fact, lenient, link_plain, now, readable, strings,
};
use crate::projects::reviews::review_identity;
use crate::sql::{count, exists, one, savepoint, text, write};

/// The people of one request.
const SPEAKERS: usize = 8;

static EMAIL: LazyLock<Schema> = LazyLock::new(|| text_schema().email());
static MATCH: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("speaker_id", text_schema().max(100)),
        ("candidate_id", text_schema().max(100).nullable()),
        ("confidence", one_of(&["high", "medium", "low"])),
        ("reason", text_schema().min(1).max(1600)),
        ("evidence_ids", array(text_schema().max(100)).min(1).max(12)),
    ])
    .strict()
});
static MATCHES: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("matches", array(MATCH.clone()).max(30))]).strict());
static REFERENCES: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\b([scf]\d+)\b").ok());

/// Whether the content of `alias` may leave this computer: always, when `remote` is false.
pub(crate) fn permitted(alias: &str, remote: &str) -> String {
    format!(
        "(NOT {remote} OR (COALESCE({alias}.data->>'remote_processing',1) NOT IN (0,'false') AND \
         NOT EXISTS(SELECT 1 FROM links pl JOIN entities project ON project.id=pl.to_id WHERE \
         pl.from_id={alias}.id AND pl.type='project' AND project.data->>'remote_processing' IN \
         (0,'false')) AND NOT EXISTS(SELECT 1 FROM sources ps JOIN fragments pf ON \
         pf.version_id=ps.current_version_id JOIN fragment_projects fp ON fp.fragment_id=pf.id \
         JOIN entities project ON project.id=fp.project_id WHERE ps.entity_id={alias}.id AND \
         project.data->>'remote_processing' IN (0,'false'))))"
    )
}

/// An email the sources name, and where.
#[derive(Clone)]
struct Candidate {
    id: String,
    email: String,
    names: Vec<String>,
    /// Kind and entity.
    origins: Vec<(&'static str, String)>,
}

impl Candidate {
    fn json(&self, id: &str) -> JsValue {
        let origin = |(kind, entity): &(&str, String)| {
            value([("kind", js(*kind)), ("entity_id", js(entity.as_str()))])
        };
        value([
            ("id", js(id)),
            ("email", js(self.email.as_str())),
            ("names", js(self.names.clone())),
            (
                "origins",
                JsValue::Array(self.origins.iter().map(origin).collect()),
            ),
        ])
    }
}

#[derive(Default)]
struct Candidates(Vec<Candidate>);

impl Candidates {
    fn add(&mut self, email: Option<&JsValue>, name: String, kind: &'static str, entity: &str) {
        let Some(email @ JsValue::String(_)) = email else {
            return;
        };
        if EMAIL.parse(Some(&email.to_serde())).is_err() {
            return;
        }
        let email = lower(&string(Some(email)).unwrap_or_default()).into_owned();
        let at = self.0.iter().position(|known| known.email == email);
        let at = at.unwrap_or_else(|| {
            self.0.push(Candidate {
                id: hash(&js(email.as_str())),
                email,
                names: Vec::new(),
                origins: Vec::new(),
            });
            self.0.len() - 1
        });
        let candidate = &mut self.0[at];
        if !name.is_empty() && !candidate.names.contains(&name) {
            candidate.names.push(name);
        }
        let origin = (kind, entity.to_owned());
        if !candidate.origins.contains(&origin) {
            candidate.origins.push(origin);
        }
    }
}

struct Context {
    speakers: Vec<Entity>,
    candidates: Vec<Candidate>,
    fragments: Vec<Row>,
    meetings: JsValue,
    /// Of what the answer depends on.
    key: String,
}

/// `None` when there is nobody to ask about, or it was already asked with the same people.
fn context(
    sql: &Transaction<'_>,
    source: &Source,
    remote: bool,
    model: &str,
) -> Result<Option<Context>> {
    let (allowed, meeting) = (permitted("e", "$2"), permitted("meeting", "$2"));
    let related = find(
        sql,
        &format!(
            "WITH RECURSIVE context(id,depth) AS (SELECT $1,0 UNION SELECT CASE WHEN \
             l.from_id=c.id THEN l.to_id ELSE l.from_id END,c.depth+1 FROM context c JOIN links l \
             ON (l.from_id=c.id OR l.to_id=c.id) AND l.type IN \
             ('calendar_event','meeting_document') WHERE c.depth<3) SELECT DISTINCT e.* FROM \
             context c JOIN entities e ON e.id=c.id WHERE {allowed} ORDER BY e.id LIMIT 100"
        ),
        &[source.entity.as_str().into(), Param::Bool(remote)],
    )?;
    let people = find(
        sql,
        &format!(
            "SELECT DISTINCT e.* FROM entities e WHERE e.kind='person' AND \
             e.data->>'merged_into' IS NULL AND {allowed} AND NOT EXISTS(SELECT 1 FROM links \
             membership JOIN entities meeting ON meeting.id=membership.from_id WHERE \
             membership.to_id=e.id AND membership.type='participant' AND NOT {meeting}) AND \
             (EXISTS(SELECT 1 FROM links l WHERE l.from_id IN (SELECT value FROM json_each($1)) \
             AND l.to_id=e.id AND l.type='participant') OR EXISTS(SELECT 1 FROM identities i \
             WHERE i.person_id=e.id AND i.provider=$3 AND i.account=$4)) ORDER BY e.id LIMIT 500"
        ),
        &[
            list(related.iter().map(|entity| &entity.id)),
            Param::Bool(remote),
            source.provider.as_str().into(),
            source.account.as_str().into(),
        ],
    )?;
    let mut candidates = Candidates::default();
    for person in &people {
        if person.data.string("email_status").as_deref() != Some("inferred") {
            let (email, name) = (person.data.get("email"), person.title.clone());
            candidates.add(email, name, "known_person", &person.id);
        }
    }
    for event in related.iter().filter(|entity| entity.kind == "event") {
        if let Some(JsValue::Array(invited)) = event.data.get("attendees") {
            for guest in invited {
                let name = string(guest.get("displayName")).unwrap_or_default();
                candidates.add(guest.get("email"), name, "calendar_invitee", &event.id);
            }
        }
    }
    let mut candidates = candidates.0;
    candidates.sort_by(|a, b| locale_compare(&a.email, &b.email));
    let version: [Param; 1] = [source.version.as_str().into()];
    let speakers = find(
        sql,
        "SELECT DISTINCT p.* FROM fragments f JOIN entities p ON p.id=f.speaker_id WHERE \
         f.version_id=$1 AND NULLIF(p.data->>'email','') IS NULL AND p.data->>'merged_into' IS \
         NULL AND COALESCE(p.data->>'manual_email',0) NOT IN (1,'true') ORDER BY p.id",
        &version,
    )?;
    let speaker = |person: &Entity| {
        value([
            ("id", js(person.id.as_str())),
            ("title", js(person.title.as_str())),
        ])
    };
    let known = candidates.iter().map(|known| known.json(&known.id));
    let key = hash(&value([
        ("version", js(source.version.as_str())),
        (
            "speakers",
            JsValue::Array(speakers.iter().map(speaker).collect()),
        ),
        ("candidates", JsValue::Array(known.collect())),
        ("model", js(model)),
    ]));
    let query = "SELECT metadata->>'identity_inference_key' AS key FROM versions WHERE id=$1";
    let previous = one(sql, query, &version)?;
    let asked = previous.is_some_and(|row| row.text("key") == Some(key.as_str()));
    if speakers.is_empty() || candidates.is_empty() || asked {
        return Ok(None);
    }
    let query = "SELECT id,text,speaker_id,ordinal FROM fragments WHERE version_id=$1 ORDER BY \
                 ordinal";
    let meeting = |entity: &Entity| {
        value([
            ("id", js(entity.id.as_str())),
            ("title", js(entity.title.as_str())),
            ("kind", js(entity.kind.as_str())),
        ])
    };
    Ok(Some(Context {
        fragments: sql.query(query, &version)?,
        meetings: JsValue::Array(related.iter().map(meeting).collect()),
        speakers,
        candidates,
        key,
    }))
}

/// How the inference of the identities of a version ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Named {
    pub suggested: usize,
    pub refused: usize,
    /// The ones that did not wait for a person.
    pub applied: usize,
    pub usage: Usage,
}

impl Named {
    pub fn told(&self) -> JsValue {
        value([
            ("identity_suggestions", js(self.suggested)),
            ("identity_rejected", js(self.refused)),
            ("identity_auto_applied", js(self.applied)),
            ("identity_input_tokens", js(self.usage.input_tokens)),
            ("identity_output_tokens", js(self.usage.output_tokens)),
        ])
    }

    fn progress(&self, mut told: Data) -> JsValue {
        told.assign(&self.told());
        told.set("input_tokens", self.usage.input_tokens);
        told.set("output_tokens", self.usage.output_tokens);
        told.into_value()
    }
}

/// The start of the transcript and, for each speaker, some of what they say with what is said
/// around it: that is where somebody is called by a name.
fn sample<'a>(rows: &'a [Row], speakers: &[Entity]) -> Vec<&'a Row> {
    let mut places: BTreeSet<usize> = (0..rows.len().min(12)).collect();
    for speaker in speakers {
        let own = |(at, row): (usize, &Row)| {
            (row.text("speaker_id") == Some(speaker.id.as_str())).then_some(at)
        };
        let own: Vec<usize> = rows.iter().enumerate().filter_map(own).collect();
        let picks = own.len().min(8);
        for pick in 0..picks {
            let at = own[pick * own.len() / picks];
            places.extend(at.saturating_sub(1)..(at + 2).min(rows.len()));
        }
    }
    places.into_iter().map(|at| &rows[at]).collect()
}

const INSTRUCTIONS: &str = "\
    Match speakers without email to known candidates; candidate_id only from input. Infer from \
    names, aliases, introductions, context; inference is not confirmed identity. Calendar \
    invitees may not have attended. Similar name, domain or ruling out other invitees never alone \
    justify high confidence; consider namesakes, bots, shared rooms. If several are plausible, \
    lower confidence or abstain. One proposal per speaker, citing at least one of its utterances. \
    Copy speaker_id s1/s2/etc, candidate_id c1/c2/etc, evidence_ids f1/f2/etc verbatim; omit \
    speakers with no candidate, never null. High confidence auto-applies without human review: \
    only for direct evidence (introduces self or is called by that name, or candidate is a known \
    person with the same full name). Existing, confirmed or dismissed proposals do not prove \
    identity. Write reason in neutral Spanish (no voseo): evidence and doubts, readable names and \
    emails, no s1/c1/f1 codes.";

/// What one request is about. Models copy a short reference better than an id.
struct Batch<'a> {
    speakers: &'a [Entity],
    candidates: &'a [Candidate],
    fragments: Vec<&'a Row>,
}

/// The item that a reference such as `s3` names.
pub(crate) fn named<'a, T>(items: &'a [T], letter: char, reference: &str) -> Option<&'a T> {
    let number: usize = reference.strip_prefix(letter)?.parse().ok()?;
    let item = items.get(number.checked_sub(1)?)?;
    (format!("{letter}{number}") == reference).then_some(item)
}

/// A proposal of the model with the ids of what it named.
struct Proposal {
    speaker: String,
    candidate: Candidate,
    confidence: String,
    reason: String,
    evidence: Vec<String>,
}

impl Batch<'_> {
    fn content(&self, source: &Source, meetings: &JsValue) -> JsValue {
        let speaker = |(at, person): (usize, &Entity)| {
            value([
                ("id", js(format!("s{}", at + 1))),
                ("name", js(person.title.as_str())),
            ])
        };
        let candidate = |(at, known): (usize, &Candidate)| known.json(&format!("c{}", at + 1));
        let fragment = |(at, row): (usize, &&Row)| {
            let own = |person: &Entity| row.text("speaker_id") == Some(person.id.as_str());
            let who = match self.speakers.iter().position(own) {
                Some(at) => format!("s{}", at + 1),
                None => "other".to_owned(),
            };
            value([
                ("id", js(format!("f{}", at + 1))),
                ("speaker_id", js(who)),
                ("ordinal", js(count(Some(row), "ordinal"))),
                ("text", JsValue::String(head(&text(row, "text"), 800))),
            ])
        };
        value([
            ("title", js(source.title.as_str())),
            ("meetings", meetings.clone()),
            (
                "speakers",
                JsValue::Array(self.speakers.iter().enumerate().map(speaker).collect()),
            ),
            (
                "candidates",
                JsValue::Array(self.candidates.iter().enumerate().map(candidate).collect()),
            ),
            (
                "fragments",
                JsValue::Array(self.fragments.iter().enumerate().map(fragment).collect()),
            ),
        ])
    }

    fn readable(&self, reason: &str) -> String {
        readable(reason, &REFERENCES, |reference| {
            let speaker = named(self.speakers, 's', reference).map(|person| person.title.clone());
            let email = || named(self.candidates, 'c', reference).map(|known| known.email.clone());
            let place = |row: &&Row| format!("fragmento #{}", count(Some(row), "ordinal") + 1.0);
            let fragment = || named(&self.fragments, 'f', reference).map(place);
            speaker.or_else(email).or_else(fragment)
        })
    }

    /// The first proposal for each speaker that cites something they said, and how many are wrong.
    fn proposals(&self, answer: &Value) -> (Vec<Proposal>, usize) {
        let (matches, mut refused) = lenient(answer, "matches", &MATCH);
        let mut proposals: Vec<Proposal> = Vec::new();
        for given in matches {
            // To abstain is not a mistake.
            let Some(candidate) = given["candidate_id"].as_str() else {
                continue;
            };
            let field = |key: &str| given[key].as_str().unwrap_or_default();
            let speaker = named(self.speakers, 's', field("speaker_id"));
            let candidate = named(self.candidates, 'c', candidate);
            let cited = strings(&given["evidence_ids"]);
            let cited = cited.iter().map(|id| named(&self.fragments, 'f', id));
            let cited: Option<Vec<&&Row>> = cited.collect();
            let (Some(speaker), Some(candidate), Some(cited)) = (speaker, candidate, cited) else {
                refused += 1;
                continue;
            };
            let own = |row: &&&Row| row.text("speaker_id") == Some(speaker.id.as_str());
            let known = proposals.iter().any(|known| known.speaker == speaker.id);
            if known || !cited.iter().any(own) {
                refused += 1;
                continue;
            }
            proposals.push(Proposal {
                speaker: speaker.id.clone(),
                candidate: candidate.clone(),
                confidence: field("confidence").to_owned(),
                reason: self.readable(field("reason")),
                evidence: cited.iter().map(|row| text(row, "id")).collect(),
            });
        }
        (proposals, refused)
    }
}

/// Saves the proposal, unless the speaker has an email by now or it was already made.
fn propose(
    sql: &Transaction<'_>,
    source: &Source,
    proposal: &Proposal,
    model: &str,
) -> Result<Option<String>> {
    let person = require_entity(sql, &proposal.speaker, Some("person"))?;
    let settled = ["email", "manual_email", "merged_into"];
    if settled.iter().any(|key| person.data.truthy(key)) {
        return Ok(None);
    }
    let candidate = &proposal.candidate;
    let key = hash(&value([
        ("category", js("identity_match")),
        ("person", js(person.id.as_str())),
        ("email", js(candidate.email.as_str())),
        ("version", js(source.version.as_str())),
    ]));
    let known = exists(
        sql,
        "SELECT id FROM entities WHERE kind='fact' AND data->>'category'='identity_match' AND \
         (data->>'dedupe_key'=$1 OR (data->>'speaker_id'=$2 AND data->'candidate'->>'email'=$3 \
         AND data->>'review_state' IN ('accepted','rejected')))",
        &[
            key.as_str().into(),
            person.id.as_str().into(),
            candidate.email.as_str().into(),
        ],
    )?;
    if known {
        return Ok(None);
    }
    let said = format!("{} → {}", person.title, candidate.email);
    let data = value([
        ("category", js("identity_match")),
        ("text", js(said.as_str())),
        ("speaker_id", js(person.id.as_str())),
        ("speaker_name", js(person.title.as_str())),
        ("candidate", candidate.json(&candidate.id)),
        ("confidence", js(proposal.confidence.as_str())),
        ("reason", js(proposal.reason.as_str())),
        ("review_state", js("pending")),
        ("identity_status", js("inferred")),
        ("source_version", js(source.version.as_str())),
        ("model", js(model)),
        ("prompt_version", js("identity-v2")),
        ("dedupe_key", js(key)),
        ("stale", js(false)),
    ]);
    let id = new_id();
    let title = head(&said, 500).to_string_lossy();
    add_fact(sql, &id, title, data, &proposal.evidence)?;
    link_plain(sql, &id, &source.entity, "derived_from")?;
    link_plain(sql, &id, &person.id, "identity_subject")?;
    let after = value([
        ("proposal_id", js(id.as_str())),
        ("email", js(candidate.email.as_str())),
        ("confidence", js(proposal.confidence.as_str())),
    ]);
    note(sql, &person.id, "identity.proposed", "ai", after)?;
    Ok(Some(id))
}

/// Accepts a proposal that needs nobody. When something is in the way it stays pending, with why.
pub(crate) fn apply(sql: &Transaction<'_>, proposal: &str) -> Result<bool> {
    let applied = savepoint(sql, |sql| {
        review_identity(sql, proposal, "accepted", "ai:auto", true)
    });
    match applied {
        Ok(_) => Ok(true),
        Err(Error::Refused(error)) => {
            sql.query(
                "UPDATE entities SET \
                 data=jsonb_merge(data,json_object('auto_apply_blocked',$2)),updated_at=now() \
                 WHERE id=$1",
                &[proposal.into(), error.message.into()],
            )?;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Asks who the speakers without an email are.
pub(crate) async fn infer(work: Work<'_>, source: &Source) -> Result<Named, JobFailure> {
    let Work {
        store, config, run, ..
    } = work;
    let (own, model) = (source.clone(), config.extraction_model.clone());
    let remote = config.extracts_remotely();
    let read = store.read(move |sql| context(sql, &own, remote, &model));
    let mut totals = Named::default();
    let Some(context) = read.await? else {
        return Ok(totals);
    };
    let stage = |extra: &[(&str, JsValue)]| {
        let mut told = Data::default();
        told.set("stage", "identity_inference");
        for (key, value) in extra {
            told.put((*key).into(), value.clone());
        }
        told
    };
    let parts = context.speakers.chunks(SPEAKERS);
    let start = stage(&[
        ("identity_batches", js(parts.len())),
        ("identity_batch", js(0)),
    ]);
    run.progress(totals.progress(start)).await?;
    for (at, speakers) in parts.enumerate() {
        run.check()?;
        let batch = Batch {
            speakers,
            candidates: &context.candidates,
            fragments: sample(&context.fragments, speakers),
        };
        let start = stage(&[
            ("identity_current_batch", js(at + 1)),
            ("request_started_at", now()),
        ]);
        run.progress(start.into_value()).await?;
        let content = batch.content(source, &context.meetings);
        let given = work
            .extractor()
            .ask(INSTRUCTIONS, content, &MATCHES)
            .await?;
        run.check()?;
        let (proposals, refused) = batch.proposals(&given.answer);
        totals.refused += refused;
        totals.usage.input_tokens += given.usage.input_tokens;
        totals.usage.output_tokens += given.usage.output_tokens;
        let (own, automatic) = (source.clone(), config.identity_auto_merge);
        let save = move |sql: &Transaction<'_>| {
            let message = "La fuente cambió; volvé a inferir sus identidades";
            own.check_current(sql, message)?;
            let (mut suggested, mut applied) = (0, 0);
            for proposal in &proposals {
                let Some(id) = propose(sql, &own, proposal, &given.usage.model)? else {
                    continue;
                };
                suggested += 1;
                if automatic && proposal.confidence == "high" && apply(sql, &id)? {
                    applied += 1;
                }
            }
            Ok((suggested, applied))
        };
        let (suggested, applied) = write(&store.context.db, save).await?;
        if applied > 0 {
            store.changed();
        }
        totals.suggested += suggested;
        totals.applied += applied;
        let mut told = Data::default();
        told.set("identity_batch", at + 1);
        run.progress(totals.progress(told)).await?;
    }
    if totals.refused == 0 {
        let query = "UPDATE versions SET \
                     metadata=jsonb_merge(metadata,json_object('identity_inference_key',$2)) \
                     WHERE id=$1";
        let params = vec![source.version.as_str().into(), context.key.into()];
        let done = store.context.db.query(query, params).await;
        done.map_err(Error::from)?;
    }
    Ok(totals)
}
