//! People saved more than once: the ones with the same email are joined, and a model compares the
//! ones whose names are close.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use hub_contracts::schema::{Schema, array, boolean, object, one_of, string as text_schema};
use hub_js::{JsValue, lower};
use hub_store::{Param, Row, Transaction};
use regress::Regex;
use serde_json::{Value, json};

use crate::ai::AiConfig;
use crate::data::{Data, hash, head, js, object as value};
use crate::error::Result;
use crate::module::JobFailure;
use crate::projects::entities::{Entity, find, require_entity};
use crate::projects::identities::{apply, named, permitted};
use crate::projects::people::{
    DuplicateProposal, Known, choose_primary, merge_people, name_tokens, normalize_name,
    record_duplicate_proposal, settle_identity_proposals, unify_by_email,
};
use crate::projects::processing::{Work, lenient, now, readable, strings};
use crate::sql::{count, exists, one, text, texts, write};

/// The pairs one job asks about, and those of one request.
const PAIRS: usize = 200;
const BATCH: usize = 6;

static VERDICT: LazyLock<Schema> = LazyLock::new(|| {
    let evidence = array(text_schema().max(20)).max(8);
    object(vec![
        ("pair_id", text_schema().max(20)),
        ("same", boolean()),
        ("confidence", one_of(&["high", "medium", "low"])),
        ("reason", text_schema().min(1).max(1600)),
        ("evidence_ids", evidence.default(json!([]))),
    ])
    .strict()
});
static VERDICTS: LazyLock<Schema> =
    LazyLock::new(|| object(vec![("pairs", array(VERDICT.clone()).max(40))]).strict());
static REFERENCES: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\b([pf]\d+)\b").ok());

/// Whether a person may be told about outside this computer: every meeting they took part in may.
fn person_permitted(alias: &str, remote: &str) -> String {
    let meeting = permitted("meeting", remote);
    format!(
        "(NOT {remote} OR (COALESCE({alias}.data->>'remote_processing',1) NOT IN (0,'false') AND \
         NOT EXISTS(SELECT 1 FROM links membership JOIN entities meeting ON \
         meeting.id=membership.from_id WHERE membership.to_id={alias}.id AND \
         membership.type='participant' AND NOT {meeting})))"
    )
}

/// Where the provider took somebody from.
fn identity_kind(external_id: &str) -> &'static str {
    let anonymous = external_id.to_ascii_lowercase().contains("anonymous");
    if external_id.starts_with("users/") {
        "meet_user"
    } else if external_id.contains(":speaker:") {
        "docs_label"
    } else if anonymous || external_id.starts_with("conferenceRecords/") {
        "meet_anonymous"
    } else {
        "other"
    }
}

fn identity_kinds(sql: &Transaction<'_>, person: &str) -> Result<Vec<&'static str>> {
    let query = "SELECT external_id FROM identities WHERE person_id=$1";
    let rows = sql.query(query, &[person.into()])?;
    let mut kinds: Vec<&str> = rows
        .iter()
        .map(|row| identity_kind(row.text("external_id").unwrap_or_default()))
        .collect();
    kinds.sort_unstable();
    kinds.dedup();
    Ok(kinds)
}

fn email_source(data: &Data) -> &'static str {
    if !data.truthy("email") {
        return "none";
    }
    let source = data.string("email_source").unwrap_or_default();
    match source.as_str() {
        source if source.starts_with("google_people:") => "provider_verified",
        "manual" | "manual_confirmation_of_ai" => "human_confirmed",
        "ai_auto_confirmed" => "ai_inferred",
        _ if data.truthy("identity_verified") => "provider_verified",
        _ => "registered",
    }
}

/// `None` when it is empty.
fn email(person: &Entity) -> Option<String> {
    let email = person.data.string("email")?;
    (!email.is_empty()).then(|| lower(&email).into_owned())
}

/// Something a person said.
struct Sample {
    id: String,
    text: JsValue,
    source: String,
    date: JsValue,
}

/// What the model is told of a person.
struct Profile {
    entity: Entity,
    kinds: Vec<&'static str>,
    fragments: f64,
    meetings: JsValue,
    samples: Vec<Sample>,
}

impl Profile {
    fn load(sql: &Transaction<'_>, entity: &Entity, remote: bool) -> Result<Self> {
        let own: [Param; 1] = [entity.id.as_str().into()];
        let shown: [Param; 2] = [entity.id.as_str().into(), Param::Bool(remote)];
        let allowed = permitted("e", "$2");
        let query = "SELECT count(*) AS n FROM fragments WHERE speaker_id=$1";
        let fragments = one(sql, query, &own)?;
        let meetings = sql.query(
            &format!(
                "SELECT DISTINCT e.id,e.title,e.kind,e.data->>'occurred_at' AS occurred_at FROM \
                 links l JOIN entities e ON e.id=l.from_id WHERE l.to_id=$1 AND \
                 l.type='participant' AND {allowed} ORDER BY 4 DESC NULLS LAST,e.id LIMIT 6"
            ),
            &shown,
        )?;
        let samples = sql.query(
            &format!(
                "SELECT f.id,f.text,e.title AS source_title,e.data->>'occurred_at' AS occurred_at \
                 FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON \
                 s.id=v.source_id AND s.current_version_id=v.id JOIN entities e ON \
                 e.id=s.entity_id WHERE f.speaker_id=$1 AND {allowed} AND NOT EXISTS(SELECT 1 FROM \
                 fragment_projects fp JOIN entities project ON project.id=fp.project_id WHERE $2 \
                 AND fp.fragment_id=f.id AND project.data->>'remote_processing' IN (0,'false')) \
                 ORDER BY regexp_i(f.text,'(soy |me llamo|mi nombre|habla |speaking|this is )') \
                 DESC,length(f.text) DESC,f.id LIMIT 5"
            ),
            &shown,
        )?;
        let meeting = |row: &Row| {
            value([
                ("title", js(text(row, "title"))),
                ("kind", js(text(row, "kind"))),
                ("occurred_at", js(row.text("occurred_at"))),
            ])
        };
        let sample = |row: &Row| Sample {
            id: text(row, "id"),
            text: JsValue::String(head(&text(row, "text"), 320)),
            source: text(row, "source_title"),
            date: js(row.text("occurred_at")),
        };
        Ok(Self {
            kinds: identity_kinds(sql, &entity.id)?,
            fragments: count(fragments.as_ref(), "n"),
            meetings: JsValue::Array(meetings.iter().map(meeting).collect()),
            samples: samples.iter().map(sample).collect(),
            entity: entity.clone(),
        })
    }

    /// `place` is that of the person in the request, and `said` how many samples come before.
    fn json(&self, place: usize, said: usize) -> JsValue {
        let sample = |(at, sample): (usize, &Sample)| {
            value([
                ("id", js(format!("f{}", said + at + 1))),
                ("source", js(sample.source.as_str())),
                ("date", sample.date.clone()),
                ("text", sample.text.clone()),
            ])
        };
        let known = self.entity.data.some("email").cloned();
        value([
            ("id", js(format!("p{}", place + 1))),
            ("name", js(self.entity.title.as_str())),
            ("email", known.unwrap_or(JsValue::Null)),
            ("email_source", js(email_source(&self.entity.data))),
            ("identity_kinds", kinds_json(&self.kinds)),
            ("fragments_total", js(self.fragments)),
            ("meetings", self.meetings.clone()),
            (
                "samples",
                JsValue::Array(self.samples.iter().enumerate().map(sample).collect()),
            ),
        ])
    }
}

fn kinds_json(kinds: &[&'static str]) -> JsValue {
    JsValue::Array(kinds.iter().map(|kind| js(*kind)).collect())
}

#[derive(Clone, Copy)]
struct Signals {
    same_transcript: bool,
    linked_sources: bool,
    same_name: bool,
}

impl Signals {
    fn of(sql: &Transaction<'_>, a: &Entity, b: &Entity) -> Result<Self> {
        let pair: [Param; 2] = [a.id.as_str().into(), b.id.as_str().into()];
        Ok(Self {
            same_transcript: exists(
                sql,
                "SELECT 1 FROM fragments x JOIN fragments y ON y.version_id=x.version_id JOIN \
                 versions v ON v.id=x.version_id JOIN sources s ON s.id=v.source_id AND \
                 s.current_version_id=v.id WHERE x.speaker_id=$1 AND y.speaker_id=$2 LIMIT 1",
                &pair,
            )?,
            linked_sources: exists(
                sql,
                "SELECT 1 FROM fragments x JOIN versions vx ON vx.id=x.version_id JOIN sources sx \
                 ON sx.id=vx.source_id JOIN links l ON l.type IN \
                 ('meeting_document','calendar_event') AND (l.from_id=sx.entity_id OR \
                 l.to_id=sx.entity_id) JOIN sources sy ON sy.entity_id=CASE WHEN \
                 l.from_id=sx.entity_id THEN l.to_id ELSE l.from_id END JOIN versions vy ON \
                 vy.source_id=sy.id JOIN fragments y ON y.version_id=vy.id AND y.speaker_id=$2 \
                 WHERE x.speaker_id=$1 LIMIT 1",
                &pair,
            )?,
            same_name: normalize_name(&a.title) == normalize_name(&b.title),
        })
    }

    fn json(self) -> JsValue {
        value([
            ("both_speak_in_same_transcript", js(self.same_transcript)),
            ("appear_in_linked_sources", js(self.linked_sources)),
            ("same_normalized_name", js(self.same_name)),
        ])
    }
}

/// The same full name of two or more words, where one side is only a label of a document: then a
/// medium confidence of the model is enough.
fn corroborated(from: &Entity, into: &Entity, kinds: [&[&str]; 2]) -> bool {
    let same = normalize_name(&from.title) == normalize_name(&into.title);
    let label = |person: &Entity, kinds: &[&str]| {
        let labels = ["docs_label", "meet_anonymous"];
        let known = person.data.truthy("email") || kinds.is_empty();
        !known && kinds.iter().all(|kind| labels.contains(kind))
    };
    let [of_from, of_into] = kinds;
    same && name_tokens(&from.title).len() >= 2 && (label(from, of_from) || label(into, of_into))
}

struct Decision {
    from: Entity,
    into: Entity,
    /// Why nobody but the person may join them.
    blocked: Option<&'static str>,
    /// What lets them be joined without the person.
    rule: Option<&'static str>,
}

/// Which of the two stays, and whether they are joined now. Two different verified emails or two
/// voices in one transcript are always left to the person.
fn decide(
    sql: &Transaction<'_>,
    a: Entity,
    b: Entity,
    confidence: &str,
    config: &AiConfig,
    same_transcript: Option<bool>,
) -> Result<Decision> {
    let shared = match same_transcript {
        Some(shared) => shared,
        None => Signals::of(sql, &a, &b)?.same_transcript,
    };
    let emails = (email(&a), email(&b));
    let blocked = match emails {
        (Some(a), Some(b)) if a != b => Some("different_verified_emails"),
        _ if shared => Some("shared_transcript"),
        _ if !config.identity_auto_merge => Some("auto_merge_disabled"),
        _ => None,
    };
    let pair = [a, b];
    let first = choose_primary(sql, &pair, None)?;
    let [a, b] = pair;
    let (from, into) = if first.id == a.id { (b, a) } else { (a, b) };
    let rule = match confidence {
        _ if blocked.is_some() => None,
        "high" => Some("high_confidence"),
        "medium" => {
            let of_from = identity_kinds(sql, &from.id)?;
            let of_into = identity_kinds(sql, &into.id)?;
            let sure = corroborated(&from, &into, [&of_from, &of_into]);
            sure.then_some("medium_corroborated")
        }
        _ => None,
    };
    Ok(Decision {
        from,
        into,
        blocked,
        rule,
    })
}

/// Looks again at a proposal that waits: the setting may have changed, or another merge may have
/// left it free. Tells whether it joined them.
fn reconsider(sql: &Transaction<'_>, id: &str, config: &AiConfig) -> Result<bool> {
    let proposal = require_entity(sql, id, Some("fact"))?;
    let said = |key: &str| proposal.data.string(key).unwrap_or_default();
    if said("review_state") != "pending" {
        return Ok(false);
    }
    let (from, into) = (said("from_id"), said("into_id"));
    let query = "SELECT id FROM entities WHERE kind='person' AND id IN ($1,$2)";
    let present = sql.query(query, &[from.as_str().into(), into.as_str().into()])?;
    if present.len() < 2 {
        // It is of somebody who was deleted.
        sql.query("DELETE FROM entities WHERE id=$1", &[id.into()])?;
        return Ok(false);
    }
    let a = require_entity(sql, &from, Some("person"))?;
    let b = require_entity(sql, &into, Some("person"))?;
    if a.data.truthy("merged_into") || b.data.truthy("merged_into") {
        return Ok(false);
    }
    let decision = decide(sql, a, b, &said("confidence"), config, None)?;
    let Some(rule) = decision.rule else {
        let known = proposal.data.string("blocked");
        if known.as_deref() != decision.blocked {
            let blocked = match decision.blocked {
                Some(reason) => value([("blocked", js(reason))]),
                None => value([]),
            };
            sql.query(
                "UPDATE entities SET data=jsonb_merge(json_remove(data,'$.blocked'),$2),\
                 updated_at=now() WHERE id=$1",
                &[id.into(), Param::Json(blocked)],
            )?;
        }
        return Ok(false);
    };
    let (from, into) = (&decision.from, &decision.into);
    merge_people(sql, &from.id, &into.id, "ai:auto", "ai_high_confidence")?;
    sql.query(
        "UPDATE entities SET data=jsonb_merge(json_remove(data,'$.blocked'),\
         json_object('review_state','accepted','reviewed_by','ai:auto','applied','merged',\
         'applied_rule',$2,'from_id',$3,'into_id',$4,'from_name',$5,'into_name',$6)),\
         updated_at=now() WHERE id=$1",
        &[
            id.into(),
            rule.into(),
            from.id.as_str().into(),
            into.id.as_str().into(),
            from.title.as_str().into(),
            into.title.as_str().into(),
        ],
    )?;
    Ok(true)
}

struct Pair {
    a: String,
    b: String,
    signals: Signals,
    /// Of what the answer depends on.
    key: String,
}

/// The pairs to ask about, with the profiles of their people: neither those that wait for the
/// person or that they already refused, nor those asked before with the same context.
fn candidates(
    sql: &Transaction<'_>,
    remote: bool,
    model: &str,
) -> Result<(Vec<Pair>, HashMap<String, Profile>)> {
    let allowed = person_permitted("e", "$1");
    let people = find(
        sql,
        &format!(
            "SELECT e.* FROM entities e WHERE e.kind='person' AND e.data->>'merged_into' IS NULL \
             AND {allowed} ORDER BY e.created_at,e.id LIMIT 5000"
        ),
        &[Param::Bool(remote)],
    )?;
    let people: Vec<(Entity, Option<String>, Known)> = people
        .into_iter()
        .map(|person| {
            let email = email(&person);
            let known = Known::new(&person.title, email.as_deref());
            (person, email, known)
        })
        .collect();
    let (mut near, mut same) = (Vec::new(), Vec::new());
    for (at, a) in people.iter().enumerate() {
        for b in &people[at + 1..] {
            // One email is of one person: those were joined, or are a conflict to review.
            let joined = a.1.is_some() && a.1 == b.1;
            if !joined && a.2.is_related(&b.2) {
                let of = if a.2.name == b.2.name {
                    &mut same
                } else {
                    &mut near
                };
                of.push((&a.0, &b.0));
            }
        }
    }
    same.append(&mut near);
    let mut profiles = HashMap::new();
    let mut pairs = Vec::new();
    for (a, b) in same {
        if pairs.len() >= PAIRS {
            break;
        }
        let previous = sql.query(
            "SELECT data->>'review_state' AS state,COALESCE(data->>'reviewed_by','ai') AS \
             reviewer,data->>'dedupe_key' AS key FROM entities WHERE kind='fact' AND \
             data->>'category'='person_duplicate' AND ((data->>'from_id'=$1 AND \
             data->>'into_id'=$2) OR (data->>'from_id'=$2 AND data->>'into_id'=$1))",
            &[a.id.as_str().into(), b.id.as_str().into()],
        )?;
        let of_person = |row: &Row| match row.text("state") {
            Some("pending") => true,
            Some("rejected") => !text(row, "reviewer").starts_with("ai"),
            _ => false,
        };
        if previous.iter().any(of_person) {
            continue;
        }
        for person in [a, b] {
            if !profiles.contains_key(&person.id) {
                let profile = Profile::load(sql, person, remote)?;
                profiles.insert(person.id.clone(), profile);
            }
        }
        let (Some(of_a), Some(of_b)) = (profiles.get(&a.id), profiles.get(&b.id)) else {
            continue;
        };
        let signals = Signals::of(sql, a, b)?;
        let mut ids = [a.id.as_str(), b.id.as_str()];
        ids.sort_unstable();
        let both = |of: &dyn Fn(&Profile) -> JsValue| JsValue::Array(vec![of(of_a), of(of_b)]);
        let key = hash(&value([
            ("pair", JsValue::Array(ids.map(js).to_vec())),
            ("model", js(model)),
            ("names", both(&|of| js(of.entity.title.as_str()))),
            (
                "emails",
                both(&|of| {
                    let email = of.entity.data.some("email").cloned();
                    email.unwrap_or(JsValue::Null)
                }),
            ),
            ("kinds", both(&|of| kinds_json(&of.kinds))),
            ("signals", signals.json()),
            (
                "samples",
                both(&|of| {
                    let ids = of.samples.iter().map(|sample| js(sample.id.as_str()));
                    JsValue::Array(ids.collect())
                }),
            ),
        ]));
        if !previous
            .iter()
            .any(|row| row.text("key") == Some(key.as_str()))
        {
            pairs.push(Pair {
                a: a.id.clone(),
                b: b.id.clone(),
                signals,
                key,
            });
        }
    }
    Ok((pairs, profiles))
}

const INSTRUCTIONS: &str = "\
    Decide if each profile pair is the same real person. Profiles: name, email, email origin, \
    identity kind (meet_user: Google account in Meet; docs_label: speaker label copied from a \
    document; meet_anonymous: participant without account), meetings, utterance count, samples. \
    Signals: both_speak_in_same_transcript=true: both speak as distinct people in one transcript, \
    almost surely different. appear_in_linked_sources=true: one speaks in a document linked to \
    the meeting where the other speaks; with a shared name, likely one person recorded twice. \
    Namesakes exist: similar name alone never justifies high confidence. Distinct verified emails \
    may be two accounts of one person (e.g. two domains of one company) but need human review: \
    medium at most. Bots, recorders, notetakers (service names, no human utterances) are not \
    people: same=false. High confidence with same=true auto-applies without human review: only if \
    the name matches and context supports it. At medium, the system merges alone only if full \
    names are identical and one side is a document label without email; otherwise a person \
    reviews. Copy pair_id d1/d2/etc and evidence_ids f1/f2/etc verbatim. Write reason in neutral \
    Spanish (no voseo): 1-2 sentences on evidence and doubts, readable names, no p1/f1 codes.";

/// What the model said of a pair, with the ids of what it named.
struct Verdict {
    a: String,
    b: String,
    signals: Signals,
    key: String,
    same: bool,
    confidence: String,
    reason: String,
    evidence: Vec<String>,
}

enum Outcome {
    /// One of the two was joined to somebody in the meantime.
    Gone,
    Different,
    Merged,
    Proposed,
}

impl Verdict {
    fn save(&self, sql: &Transaction<'_>, config: &AiConfig, model: &str) -> Result<Outcome> {
        let a = require_entity(sql, &self.a, Some("person"))?;
        let b = require_entity(sql, &self.b, Some("person"))?;
        if a.data.truthy("merged_into") || b.data.truthy("merged_into") {
            return Ok(Outcome::Gone);
        }
        let shared = Some(self.signals.same_transcript);
        let decision = decide(sql, a, b, &self.confidence, config, shared)?;
        let (from, into) = (&decision.from, &decision.into);
        let record = |state: &str, extra: Vec<(&'static str, &str)>| {
            let model = [("model", model)];
            let of = |key: &str| extra.iter().find(|(name, _)| *name == key);
            let order = ["reviewed_by", "model", "blocked", "applied", "applied_rule"];
            let given = order.iter().filter_map(|key| {
                let known = of(key).or_else(|| model.iter().find(|(name, _)| name == key));
                known.map(|(key, value)| (*key, js(*value)))
            });
            let signals = ("signals", self.signals.json());
            let proposal = DuplicateProposal {
                from,
                into,
                basis: "ai",
                verdict: if self.same { "same" } else { "different" },
                confidence: &self.confidence,
                reason: &self.reason,
                dedupe_key: &self.key,
                review_state: state,
                extra: given.chain([signals]).collect(),
                evidence_ids: self.evidence.clone(),
            };
            record_duplicate_proposal(sql, &proposal).map(drop)
        };
        if !self.same {
            record("rejected", vec![("reviewed_by", "ai")])?;
            return Ok(Outcome::Different);
        }
        if let Some(rule) = decision.rule {
            merge_people(sql, &from.id, &into.id, "ai:auto", "ai_high_confidence")?;
            let applied = [("applied", "merged"), ("applied_rule", rule)];
            let by = [("reviewed_by", "ai:auto")];
            record("accepted", by.into_iter().chain(applied).collect())?;
            return Ok(Outcome::Merged);
        }
        let blocked = decision.blocked.map(|reason| ("blocked", reason));
        record("pending", blocked.into_iter().collect())?;
        Ok(Outcome::Proposed)
    }
}

/// The pairs of one request.
struct Batch<'a> {
    pairs: &'a [Pair],
    /// Two by pair.
    people: Vec<&'a Profile>,
    /// With the place of their person.
    samples: Vec<(usize, &'a Sample)>,
}

impl<'a> Batch<'a> {
    fn new(pairs: &'a [Pair], profiles: &'a HashMap<String, Profile>) -> Self {
        let people = pairs.iter().flat_map(|pair| [&pair.a, &pair.b]);
        let people: Vec<&Profile> = people.filter_map(|id| profiles.get(id)).collect();
        let samples = people.iter().enumerate();
        let samples =
            samples.flat_map(|(at, person)| person.samples.iter().map(move |said| (at, said)));
        Self {
            samples: samples.collect(),
            pairs,
            people,
        }
    }

    fn content(&self) -> JsValue {
        let person = |place: usize| {
            let said = self.samples.iter().filter(|(at, _)| *at < place).count();
            self.people[place].json(place, said)
        };
        let pair = |(at, pair): (usize, &Pair)| {
            value([
                ("pair_id", js(format!("d{}", at + 1))),
                ("a", person(at * 2)),
                ("b", person(at * 2 + 1)),
                ("signals", pair.signals.json()),
            ])
        };
        let pairs = self.pairs.iter().enumerate().map(pair).collect();
        value([("pairs", JsValue::Array(pairs))])
    }

    /// The first verdict on each pair, and how many are wrong.
    fn verdicts(&self, answer: &Value) -> (Vec<Verdict>, usize) {
        let (given, mut refused) = lenient(answer, "pairs", &VERDICT);
        let mut seen = HashSet::new();
        let mut verdicts = Vec::new();
        for given in given {
            let field = |key: &str| given[key].as_str().unwrap_or_default();
            let place = named(self.pairs, 'd', field("pair_id"));
            let Some(pair) = place.filter(|pair| seen.insert(pair.key.clone())) else {
                refused += 1;
                continue;
            };
            let of_pair = |at: usize| {
                let person = &self.people[at].entity.id;
                *person == pair.a || *person == pair.b
            };
            let cited = |reference: &String| {
                let (at, sample) = named(&self.samples, 'f', reference)?;
                of_pair(*at).then(|| sample.id.clone())
            };
            let evidence = strings(&given["evidence_ids"]);
            verdicts.push(Verdict {
                a: pair.a.clone(),
                b: pair.b.clone(),
                signals: pair.signals,
                key: pair.key.clone(),
                same: given["same"] == true,
                confidence: field("confidence").to_owned(),
                reason: self.readable(field("reason")),
                evidence: evidence.iter().filter_map(cited).collect(),
            });
        }
        (verdicts, refused)
    }

    fn readable(&self, reason: &str) -> String {
        readable(reason, &REFERENCES, |reference| {
            let person = named(&self.people, 'p', reference);
            let person = person.map(|profile| profile.entity.title.clone());
            person.or_else(|| {
                let (_, sample) = named(&self.samples, 'f', reference)?;
                Some(format!("una intervención en {}", sample.source))
            })
        })
    }
}

#[derive(Default)]
struct Totals {
    email_groups: usize,
    email_merged: usize,
    email_conflicts: usize,
    identities_applied: usize,
    pairs: usize,
    batches: usize,
    batch: usize,
    auto_merged: usize,
    proposals: usize,
    different: usize,
    refused: usize,
    input_tokens: f64,
    output_tokens: f64,
}

impl Totals {
    /// Over `told`.
    fn over(&self, mut told: Data) -> Data {
        for (key, total) in [
            ("dedupe_email_groups", self.email_groups),
            ("dedupe_email_merged", self.email_merged),
            ("dedupe_email_conflicts", self.email_conflicts),
            ("dedupe_identities_applied", self.identities_applied),
            ("dedupe_pairs", self.pairs),
            ("dedupe_batches", self.batches),
            ("dedupe_batch", self.batch),
            ("dedupe_auto_merged", self.auto_merged),
            ("dedupe_proposals", self.proposals),
            ("dedupe_different", self.different),
            ("dedupe_rejected", self.refused),
        ] {
            told.set(key, total);
        }
        told.set("input_tokens", self.input_tokens);
        told.set("output_tokens", self.output_tokens);
        told
    }

    fn told(&self) -> JsValue {
        self.over(Data::default()).into_value()
    }

    fn complete(&self, extraction: &str) -> JsValue {
        let mut told = Data::default();
        told.set("stage", "complete");
        let mut told = self.over(told);
        told.set("extraction", extraction);
        told.into_value()
    }
}

/// One pass over everybody: first what needs no model, then the profiles with close names.
pub(crate) async fn dedupe(work: Work<'_>) -> Result<(), JobFailure> {
    let Work {
        store, config, run, ..
    } = work;
    let db = &store.context.db;
    let remote = config.extracts_remotely();
    let mut totals = Totals::default();
    let start = Data::new(Some(&value([
        ("stage", js("dedupe_people")),
        ("provider", js(config.extraction.as_str())),
        ("model", js(config.extraction_model.as_str())),
        ("source_title", js("Personas de la memoria")),
    ])));
    run.progress(totals.over(start).into_value()).await?;
    write(db, |sql| settle_identity_proposals(sql).map(drop)).await?;
    let groups = store.read(|sql| {
        Ok(sql.query(
            "SELECT min(id) AS id FROM entities WHERE kind='person' AND \
             NULLIF(data->>'email','') IS NOT NULL AND data->>'merged_into' IS NULL AND \
             COALESCE(data->>'email_status','')<>'inferred' GROUP BY lower(data->>'email') HAVING \
             count(*)>1",
            &[],
        )?)
    });
    for person in texts(&groups.await?, "id") {
        run.check()?;
        let unify = move |sql: &Transaction<'_>| {
            unify_by_email(sql, &person, "system:dedupe", "same_verified_email", false)
        };
        let unified = write(db, unify).await?;
        totals.email_groups += 1;
        totals.email_merged += unified.merged.len();
        totals.email_conflicts += unified.conflicts.len();
    }
    run.progress(totals.told()).await?;
    if config.identity_auto_merge {
        let pending = store.read(|sql| {
            Ok(sql.query(
                "SELECT e.id FROM entities e JOIN sources s ON \
                 s.current_version_id=e.data->>'source_version' WHERE e.kind='fact' AND \
                 e.data->>'category'='identity_match' AND e.data->>'review_state'='pending' AND \
                 e.data->>'confidence'='high' AND COALESCE(e.data->>'stale',0) NOT IN (1,'true') \
                 AND e.data->>'auto_apply_blocked' IS NULL ORDER BY e.created_at",
                &[],
            )?)
        });
        for proposal in texts(&pending.await?, "id") {
            run.check()?;
            let applied = write(db, move |sql| apply(sql, &proposal)).await?;
            totals.identities_applied += usize::from(applied);
        }
        run.progress(totals.told()).await?;
    }
    let pending = store.read(|sql| {
        Ok(sql.query(
            "SELECT id FROM entities WHERE kind='fact' AND data->>'category'='person_duplicate' \
             AND data->>'review_state'='pending' AND data->>'basis'='ai' AND \
             data->>'verdict'='same' AND data->>'confidence' IN ('high','medium') ORDER BY \
             created_at",
            &[],
        )?)
    });
    for proposal in texts(&pending.await?, "id") {
        let config = config.clone();
        let merged = write(db, move |sql| reconsider(sql, &proposal, &config)).await?;
        totals.auto_merged += usize::from(merged);
    }
    run.progress(totals.told()).await?;
    let missing = match config.extraction.as_str() {
        "disabled" => Some("not_configured"),
        _ if remote && !config.remote_processing_enabled => Some("disabled_for_source"),
        _ => None,
    };
    if let Some(missing) = missing {
        return run.progress(totals.complete(missing)).await;
    }
    let model = config.extraction_model.clone();
    let found = store.read(move |sql| candidates(sql, remote, &model));
    let (pairs, profiles) = found.await?;
    let parts = pairs.chunks(BATCH);
    totals.pairs = pairs.len();
    totals.batches = parts.len();
    run.progress(totals.told()).await?;
    for (at, pairs) in parts.enumerate() {
        run.check()?;
        let batch = Batch::new(pairs, &profiles);
        run.progress(value([
            ("dedupe_current_batch", js(at + 1)),
            ("request_started_at", now()),
        ]))
        .await?;
        let asked = work.extractor();
        let given = asked.ask(INSTRUCTIONS, batch.content(), &VERDICTS).await?;
        run.check()?;
        let (verdicts, refused) = batch.verdicts(&given.answer);
        totals.refused += refused;
        totals.input_tokens += given.usage.input_tokens;
        totals.output_tokens += given.usage.output_tokens;
        for verdict in verdicts {
            let (config, model) = (config.clone(), given.usage.model.clone());
            let save = move |sql: &Transaction<'_>| verdict.save(sql, &config, &model);
            match write(db, save).await? {
                Outcome::Gone => {}
                Outcome::Different => totals.different += 1,
                Outcome::Merged => totals.auto_merged += 1,
                Outcome::Proposed => totals.proposals += 1,
            }
        }
        totals.batch = at + 1;
        run.progress(totals.told()).await?;
    }
    run.progress(totals.complete("processed")).await
}
