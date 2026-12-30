//! Joining the profiles of one person, shared by the manual review, the sync of a provider and the
//! inference.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use hub_contracts::error::check;
use hub_contracts::memory::{is_space, trimmed};
use hub_js::{JsValue, locale_compare, lower};
use hub_store::{Param, Transaction};
use icu_normalizer::DecomposingNormalizerBorrowed;

use crate::data::{Data, hash, head, js, list, new_id, object, string};
use crate::error::Result;
use crate::projects::entities::{Entity, find, require_entity};
use crate::sql::{count, exists, flag, text};

const PLACEHOLDERS: [&str; 6] = [
    "participante sin identificar",
    "sin identificar",
    "unknown",
    "desconocido",
    "anonimo",
    "anonymous",
];

pub fn normalize_name(value: &str) -> String {
    let decomposed = DecomposingNormalizerBorrowed::new_nfd().normalize(value);
    let bare: String = decomposed
        .chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect();
    let kept = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    lower(&bare)
        .split(|c| !kept(c))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn name_tokens(value: &str) -> Vec<String> {
    let name = normalize_name(value);
    let long = |word: &&str| word.len() >= 2;
    name.split(' ').filter(long).map(str::to_owned).collect()
}

pub fn is_placeholder(value: &str) -> bool {
    let name = normalize_name(value);
    name.is_empty() || PLACEHOLDERS.contains(&name.as_str())
}

fn email_tokens(email: Option<&str>) -> Vec<String> {
    let local = email
        .and_then(|email| email.split('@').next())
        .unwrap_or_default();
    local
        .split(|c: char| matches!(c, '.' | '_' | '-' | '+') || c.is_ascii_digit())
        .filter(|word| word.encode_utf16().count() >= 3)
        .map(str::to_owned)
        .collect()
}

/// A shared email with compatible names is one person; with unrelated names it is a conflict for
/// the person to review.
pub fn names_compatible(a: &str, b: &str) -> bool {
    if is_placeholder(a) || is_placeholder(b) {
        return true;
    }
    let (a, b) = (name_tokens(a), name_tokens(b));
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let shared = a.iter().filter(|word| b.contains(word)).count();
    let inside = |inner: &[String], outer: &[String]| inner.iter().all(|w| outer.contains(w));
    inside(&a, &b)
        || inside(&b, &a)
        || shared >= 2
        || (shared == 1 && (a.first() == b.first() || a.last() == b.last()))
}

/// What a profile is compared by. Everybody is compared with everybody, so it is made once.
pub struct Known {
    /// As [`normalize_name`] leaves it.
    pub name: String,
    /// The words of the name and of the email.
    words: HashSet<String>,
    single: bool,
}

impl Known {
    pub fn new(title: &str, email: Option<&str>) -> Self {
        let tokens = name_tokens(title);
        let single = tokens.len() == 1;
        let mut words: HashSet<String> = tokens.into_iter().collect();
        words.extend(email_tokens(email));
        Self {
            name: normalize_name(title),
            words,
            single,
        }
    }

    /// Related enough to ask the model, which is more than [`names_compatible`] accepts.
    pub fn is_related(&self, other: &Self) -> bool {
        let shared: Vec<&String> = self.words.intersection(&other.words).collect();
        if shared.is_empty() {
            return false;
        }
        let long = |word: &&String| word.encode_utf16().count() >= 4;
        self.words.is_subset(&other.words)
            || other.words.is_subset(&self.words)
            || shared.len() >= 2
            || (shared.iter().any(long) && (self.single || other.single))
    }
}

/// The profile a merged one ended in.
pub fn resolve_canonical(sql: &Transaction<'_>, person: &str) -> Result<Entity> {
    let mut person = require_entity(sql, person, Some("person"))?;
    for _ in 0..20 {
        let Some(into) = person
            .data
            .string("merged_into")
            .filter(|id| !id.is_empty())
        else {
            return Ok(person);
        };
        person = require_entity(sql, &into, Some("person"))?;
    }
    let settled = !person.data.truthy("merged_into");
    check(
        settled,
        "La cadena de unificaciones es demasiado larga",
        409,
    )?;
    Ok(person)
}

/// A profile a provider anchors is preferred: a stable Google user or a verified email weighs more
/// than a label copied from a document. `newcomer` just acquired the shared email; on equal
/// footing its previous owner survives.
pub fn choose_primary(
    sql: &Transaction<'_>,
    people: &[Entity],
    newcomer: Option<&str>,
) -> Result<Entity> {
    let ids = || list(people.iter().map(|person| &person.id));
    let identities = sql.query(
        "SELECT person_id,external_id,verified FROM identities WHERE person_id IN (SELECT value \
         FROM json_each($1))",
        &[ids()],
    )?;
    let fragments: HashMap<String, f64> = sql
        .query(
            "SELECT speaker_id,count(*) AS n FROM fragments WHERE speaker_id IN (SELECT value \
             FROM json_each($1)) GROUP BY 1",
            &[ids()],
        )?
        .iter()
        .map(|row| (text(row, "speaker_id"), count(Some(row), "n")))
        .collect();
    let score = |person: &Entity| {
        let own = || {
            identities
                .iter()
                .filter(|row| row.text("person_id") == Some(person.id.as_str()))
        };
        let stable = own().any(|row| text(row, "external_id").starts_with("users/"));
        let source = person.data.string("email_source").unwrap_or_default();
        let points = |holds: bool, points: i32| if holds { points } else { 0 };
        points(stable, 8)
            + points(source.starts_with("google_people:"), 4)
            + points(person.data.truthy("identity_verified"), 2)
            + points(person.data.truthy("manual_email"), 1)
            + points(own().any(|row| flag(row, "verified")), 1)
            + points(is_placeholder(&person.title), -4)
            + points(newcomer == Some(person.id.as_str()), -3)
    };
    let said = |person: &Entity| fragments.get(&person.id).copied().unwrap_or_default();
    let before = |a: &&Entity, b: &&Entity| {
        score(b)
            .cmp(&score(a))
            .then_with(|| said(b).partial_cmp(&said(a)).unwrap_or(Ordering::Equal))
            .then_with(|| locale_compare(&a.created_at, &b.created_at))
            .then_with(|| locale_compare(&a.id, &b.id))
    };
    let first = people.iter().min_by(before).cloned();
    Ok(first.ok_or_else(|| hub_store::Error::rejected("empty_people"))?)
}

fn unique(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for item in items {
        if !kept.contains(&item) {
            kept.push(item);
        }
    }
    kept
}

/// `data` of the profile that stays, with what only the absorbed one knew.
fn merged_data(from: &Entity, into: &Entity) -> Data {
    let mut data = into.data.clone();
    let theirs = &from.data;
    let or = |key: &str, other: JsValue| theirs.some(key).cloned().unwrap_or(other);
    if !data.truthy("email") && theirs.truthy("email") {
        data.put("email".into(), or("email", JsValue::Null));
        data.put("email_status".into(), or("email_status", js("verified")));
        data.put("email_source".into(), or("email_source", JsValue::Null));
        data.set("manual_email", theirs.truthy("manual_email"));
    }
    let both = |data: &Data, key: &str| [data.strings(key), theirs.strings(key)].concat();
    let candidates = unique(both(&data, "email_candidates"));
    if !candidates.is_empty() {
        data.set("email_candidates", candidates);
    }
    if theirs.truthy("identity_verified") {
        data.set("identity_verified", true);
    }
    let verified = |data: &Data| data.string("identity_status").as_deref() == Some("verified");
    if !verified(&data) && (verified(theirs) || data.truthy("email")) {
        data.set("identity_status", "verified");
    }
    if data.get("identity_status").is_none() {
        let known = data.truthy("email");
        data.set(
            "identity_status",
            if known { "verified" } else { "unresolved" },
        );
    }
    let mut absorbed = data.strings("merged_from");
    absorbed.push(from.id.clone());
    absorbed.extend(theirs.strings("merged_from"));
    data.set("merged_from", unique(absorbed));
    data
}

pub fn merge_people(
    sql: &Transaction<'_>,
    from_id: &str,
    into_id: &str,
    actor: &str,
    reason: &str,
) -> Result<()> {
    check(from_id != into_id, "Elegí dos personas distintas", 422)?;
    let from = require_entity(sql, from_id, Some("person"))?;
    let into = require_entity(sql, into_id, Some("person"))?;
    let message = "La persona ya fue unificada con otra identidad";
    check(!from.data.truthy("merged_into"), message, 409)?;
    let message = "La persona destino ya fue unificada; elegí la identidad vigente";
    check(!into.data.truthy("merged_into"), message, 409)?;
    let pair = || vec![Param::from(from_id), Param::from(into_id)];
    for update in [
        "UPDATE identities SET person_id=$2 WHERE person_id=$1",
        "UPDATE fragments SET speaker_id=$2 WHERE speaker_id=$1",
        "UPDATE rules SET person_id=$2 WHERE person_id=$1",
    ] {
        sql.query(update, &pair())?;
    }
    // The names of who speaks are part of what is shared: those sources have to be sent again.
    sql.query(
        "DELETE FROM shared_source_sync WHERE entity_id IN (SELECT DISTINCT s.entity_id FROM \
         sources s JOIN fragments f ON f.version_id=s.current_version_id WHERE f.speaker_id IN \
         (SELECT value FROM json_each($1)))",
        &[list([from_id, into_id])],
    )?;
    let own = [Param::from(from_id)];
    let links = sql.query("SELECT * FROM links WHERE from_id=$1 OR to_id=$1", &own)?;
    for link in links {
        let end = |name: &str| match text(&link, name) {
            id if id == from_id => into_id.to_owned(),
            id => id,
        };
        let (a, b) = (end("from_id"), end("to_id"));
        if a != b {
            let data = Param::Json(link.json("data")?.cloned().unwrap_or(JsValue::Null));
            sql.query(
                "INSERT INTO links(id,from_id,to_id,type,data) VALUES($1,$2,$3,$4,$5) ON CONFLICT \
                 DO NOTHING",
                &[
                    new_id().into(),
                    a.into(),
                    b.into(),
                    text(&link, "type").into(),
                    data,
                ],
            )?;
        }
    }
    sql.query("DELETE FROM links WHERE from_id=$1 OR to_id=$1", &own)?;
    // Fields of type entity in the collections.
    sql.query(
        "UPDATE collection_records SET \"values\"=replace(\"values\",$1,$2),updated_at=now() \
         WHERE instr(\"values\",$1)>0",
        &[
            format!("\"{from_id}\"").into(),
            format!("\"{into_id}\"").into(),
        ],
    )?;
    let data = merged_data(&from, &into);
    let title = match is_placeholder(&into.title) && !is_placeholder(&from.title) {
        true => &from.title,
        false => &into.title,
    };
    sql.query(
        "UPDATE entities SET title=$2,data=$3,updated_at=now() WHERE id=$1",
        &[into_id.into(), title.as_str().into(), (&data).into()],
    )?;
    sql.query(
        "UPDATE entities SET data=jsonb_merge(data,json_object('merged_into',$2,'identity_status',\
         'merged','merged_at',now(),'merge_reason',$3,'merged_by',$4)),updated_at=now() WHERE \
         id=$1",
        &[from_id.into(), into_id.into(), reason.into(), actor.into()],
    )?;
    // Profiles absorbed earlier point at the survivor, so that nobody has to walk a chain.
    sql.query(
        "UPDATE entities SET data=jsonb_merge(data,json_object('merged_into',$2)),\
         updated_at=now() WHERE kind='person' AND data->>'merged_into'=$1",
        &pair(),
    )?;
    repoint_identity_proposals(sql, from_id, into_id, data.get("email"))?;
    sql.query(
        "UPDATE entities SET data=jsonb_merge(data,json_object('review_state','accepted',\
         'reviewed_by',$3,'applied','merged')),updated_at=now() WHERE kind='fact' AND \
         data->>'category'='person_duplicate' AND data->>'review_state'='pending' AND \
         ((data->>'from_id'=$1 AND data->>'into_id'=$2) OR (data->>'from_id'=$2 AND \
         data->>'into_id'=$1))",
        &[from_id.into(), into_id.into(), actor.into()],
    )?;
    for column in ["from_id", "into_id"] {
        sql.query(
            "UPDATE entities SET data=jsonb_merge(data,json_object($3,$2)),updated_at=now() WHERE \
             kind='fact' AND data->>'category'='person_duplicate' AND data->>'review_state'=\
             'pending' AND data->>$3=$1",
            &[from_id.into(), into_id.into(), column.into()],
        )?;
    }
    sql.query(
        "UPDATE entities SET data=jsonb_merge(data,'{\"review_state\":\"accepted\",\
         \"reviewed_by\":\"system:merge\",\"applied\":\"merged\"}'),updated_at=now() WHERE \
         kind='fact' AND data->>'category'='person_duplicate' AND data->>'review_state'='pending' \
         AND data->>'from_id'=data->>'into_id'",
        &[],
    )?;
    let email = from.data.some("email").cloned().unwrap_or(JsValue::Null);
    let detail = object([
        ("from_id", js(from_id)),
        ("from_title", js(from.title.as_str())),
        ("from_email", email),
        ("into_id", js(into_id)),
        ("into_title", js(title.as_str())),
        ("reason", js(reason)),
    ]);
    let absorbed = object([
        ("from_id", js(from_id)),
        ("from_title", js(from.title.as_str())),
    ]);
    for (entity, action, before) in [
        (into_id, "person.merged", absorbed),
        (
            from_id,
            "person.merged_into",
            from.data.clone().into_value(),
        ),
    ] {
        sql.query(
            "INSERT INTO changes(entity_id,action,actor,before_value,after_value) \
             VALUES($1,$2,$3,$4,$5)",
            &[
                entity.into(),
                action.into(),
                actor.into(),
                Param::Json(before),
                Param::Json(detail.clone()),
            ],
        )?;
    }
    Ok(())
}

/// Proposals about an absorbed speaker describe the profile that stays; with an email they are
/// settled.
pub fn repoint_identity_proposals(
    sql: &Transaction<'_>,
    from_id: &str,
    into_id: &str,
    email: Option<&JsValue>,
) -> Result<()> {
    sql.query(
        "UPDATE entities SET data=jsonb_merge(data,json_object('speaker_id',$2,\
         'original_speaker_id',COALESCE(data->>'original_speaker_id',$1))),updated_at=now() WHERE \
         kind='fact' AND data->>'category'='identity_match' AND data->>'speaker_id'=$1",
        &[from_id.into(), into_id.into()],
    )?;
    if let Some(email) = string(email).filter(|email| !email.is_empty()) {
        sql.query(
            "UPDATE entities SET data=jsonb_merge(data,json_object('review_state',CASE WHEN \
             lower(data->'candidate'->>'email')=$2 THEN 'accepted' ELSE 'rejected' END,\
             'reviewed_by','system:merge','applied','merged')),updated_at=now() WHERE kind='fact' \
             AND data->>'category'='identity_match' AND data->>'speaker_id'=$1 AND \
             data->>'review_state'='pending'",
            &[into_id.into(), lower(&email).into_owned().into()],
        )?;
    }
    Ok(())
}

/// Settles the proposals overtaken by events: the speaker was merged elsewhere, or already has the
/// proposed email. Returns how many.
pub fn settle_identity_proposals(sql: &Transaction<'_>) -> Result<usize> {
    let merged = sql.query(
        "SELECT DISTINCT s.id AS from_id FROM entities p JOIN entities s ON \
         s.id=p.data->>'speaker_id' WHERE p.kind='fact' AND p.data->>'category'='identity_match' \
         AND p.data->>'review_state'='pending' AND s.data->>'merged_into' IS NOT NULL",
        &[],
    )?;
    for row in &merged {
        let from = text(row, "from_id");
        let into = resolve_canonical(sql, &from)?;
        repoint_identity_proposals(sql, &from, &into.id, into.data.get("email"))?;
    }
    let settled = sql.query(
        "UPDATE entities SET data=jsonb_merge(data,'{\"review_state\":\"accepted\",\
         \"reviewed_by\":\"system:settled\",\"applied\":\"already_had_email\"}'),updated_at=now() \
         WHERE kind='fact' AND data->>'category'='identity_match' AND data->>'review_state'=\
         'pending' AND EXISTS(SELECT 1 FROM entities s WHERE s.id=entities.data->>'speaker_id' \
         AND lower(s.data->>'email')=lower(entities.data->'candidate'->>'email')) RETURNING id",
        &[],
    )?;
    Ok(merged.len() + settled.len())
}

pub struct DuplicateProposal<'a> {
    pub from: &'a Entity,
    pub into: &'a Entity,
    pub basis: &'static str,
    pub verdict: &'a str,
    pub confidence: &'a str,
    pub reason: &'a str,
    pub dedupe_key: &'a str,
    pub review_state: &'a str,
    /// `reviewed_by`, `model`, `blocked`, `applied`, `applied_rule` and `signals`, in this order
    /// and only the ones with a value.
    pub extra: Vec<(&'static str, JsValue)>,
    pub evidence_ids: Vec<String>,
}

/// `None` when that same proposal was already recorded.
pub fn record_duplicate_proposal(
    sql: &Transaction<'_>,
    input: &DuplicateProposal<'_>,
) -> Result<Option<String>> {
    let known = exists(
        sql,
        "SELECT id FROM entities WHERE kind='fact' AND data->>'category'='person_duplicate' AND \
         data->>'dedupe_key'=$1",
        &[input.dedupe_key.into()],
    )?;
    if known {
        return Ok(None);
    }
    let (from, into) = (input.from, input.into);
    let (id, label) = (new_id(), format!("{} ≈ {}", from.title, into.title));
    let email = |person: &Entity| person.data.some("email").cloned().unwrap_or(JsValue::Null);
    let mut data = Data::new(Some(&object([
        ("category", js("person_duplicate")),
        ("text", js(label.as_str())),
        ("from_id", js(from.id.as_str())),
        ("into_id", js(into.id.as_str())),
        ("from_name", js(from.title.as_str())),
        ("into_name", js(into.title.as_str())),
        ("from_email", email(from)),
        ("into_email", email(into)),
        ("basis", js(input.basis)),
        ("verdict", js(input.verdict)),
        ("confidence", js(input.confidence)),
        ("reason", JsValue::String(head(input.reason, 1600))),
        ("review_state", js(input.review_state)),
    ])));
    for (key, value) in &input.extra {
        data.put((*key).into(), value.clone());
    }
    data.set("prompt_version", "dedupe-v1");
    data.set("dedupe_key", input.dedupe_key);
    data.set("stale", false);
    let title = head(&label, 500).to_string_lossy();
    sql.query(
        "INSERT INTO entities(id,kind,title,data) VALUES($1,'fact',$2,$3)",
        &[id.as_str().into(), title.into(), (&data).into()],
    )?;
    for evidence in unique(input.evidence_ids.iter().cloned()) {
        sql.query(
            "INSERT INTO evidence VALUES($1,$2) ON CONFLICT DO NOTHING",
            &[id.as_str().into(), evidence.into()],
        )?;
    }
    for person in unique([from.id.clone(), into.id.clone()]) {
        sql.query(
            "INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'identity_subject') ON \
             CONFLICT DO NOTHING",
            &[new_id().into(), id.as_str().into(), person.into()],
        )?;
    }
    let author = data
        .string("reviewed_by")
        .unwrap_or_else(|| "ai".to_owned());
    let after = object([
        ("proposal_id", js(id.as_str())),
        ("from_id", js(from.id.as_str())),
        ("verdict", js(input.verdict)),
        ("confidence", js(input.confidence)),
    ]);
    sql.query(
        "INSERT INTO changes(entity_id,action,actor,after_value) \
         VALUES($1,'duplicate.proposed',$2,$3)",
        &[into.id.as_str().into(), author.into(), Param::Json(after)],
    )?;
    Ok(Some(id))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Unified {
    /// The profile that stays, which may not be the one asked about.
    pub person_id: String,
    pub merged: Vec<String>,
    pub conflicts: Vec<String>,
}

/// Folds every active profile with the verified email of this person into one. `force` is for a
/// person who confirmed this exact association: without it, unrelated names become a conflict to
/// review.
pub fn unify_by_email(
    sql: &Transaction<'_>,
    person_id: &str,
    actor: &str,
    reason: &str,
    force: bool,
) -> Result<Unified> {
    let person = require_entity(sql, person_id, Some("person"))?;
    let mut unified = Unified {
        person_id: person_id.to_owned(),
        merged: Vec::new(),
        conflicts: Vec::new(),
    };
    let email = person.data.string("email").unwrap_or_default();
    let email = lower(&email).into_owned();
    if email.is_empty() || person.data.truthy("merged_into") {
        return Ok(unified);
    }
    let group = find(
        sql,
        "SELECT * FROM entities WHERE kind='person' AND lower(data->>'email')=$1 AND \
         data->>'merged_into' IS NULL AND COALESCE(data->>'email_status','') <> 'inferred' ORDER \
         BY id",
        &[email.as_str().into()],
    )?;
    if group.len() < 2 {
        return Ok(unified);
    }
    let primary = choose_primary(sql, &group, Some(person_id))?;
    for other in group.iter().filter(|other| other.id != primary.id) {
        if force || names_compatible(&other.title, &primary.title) {
            merge_people(sql, &other.id, &primary.id, actor, reason)?;
            unified.merged.push(other.id.clone());
            continue;
        }
        let names = [other.title.as_str(), primary.title.as_str()].map(js);
        let key = hash(&object([
            ("basis", js("same_email")),
            ("from", js(other.id.as_str())),
            ("into", js(primary.id.as_str())),
            ("email", js(email.as_str())),
            ("names", JsValue::Array(names.to_vec())),
        ]));
        let rejected = exists(
            sql,
            "SELECT 1 FROM entities WHERE kind='fact' AND data->>'category'='person_duplicate' AND \
             data->>'review_state'='rejected' AND COALESCE(data->>'reviewed_by','ai') NOT LIKE \
             'ai%' AND ((data->>'from_id'=$1 AND data->>'into_id'=$2) OR (data->>'from_id'=$2 AND \
             data->>'into_id'=$1))",
            &[other.id.as_str().into(), primary.id.as_str().into()],
        )?;
        if !rejected {
            let reason = format!(
                "Comparten el email {email}, pero los nombres «{}» y «{}» no coinciden. Revisá si \
                 es la misma persona o si uno de los correos está mal asignado.",
                other.title, primary.title
            );
            let proposal = DuplicateProposal {
                from: other,
                into: &primary,
                basis: "same_email",
                verdict: "conflict",
                confidence: "low",
                reason: &reason,
                dedupe_key: &key,
                review_state: "pending",
                extra: Vec::new(),
                evidence_ids: Vec::new(),
            };
            record_duplicate_proposal(sql, &proposal)?;
        }
        unified.conflicts.push(other.id.clone());
    }
    unified.person_id = primary.id;
    Ok(unified)
}

/// Text compared without case or repeated spaces.
pub(crate) fn folded(value: &str) -> String {
    let composed = icu_normalizer::ComposingNormalizerBorrowed::new_nfkc().normalize(value);
    let lowered = lower(&composed);
    trimmed(&lowered)
        .split(is_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
