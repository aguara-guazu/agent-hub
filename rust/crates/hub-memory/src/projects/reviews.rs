//! What waits for a person to look at: facts, people without an identity, sources without a project
//! and the identities and duplicates that were proposed.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, number, object, one_of, string};
use hub_js::{JsValue, lower};
use hub_store::{Param, Transaction};
use serde_json::Value;

use crate::Scope;
use crate::data::{Data, js, object as value, string as text_of, truthy};
use crate::error::Result;
use crate::projects::entities::{Entity, audit, find, note, require_entity};
use crate::projects::listing;
use crate::projects::people::{merge_people, names_compatible, resolve_canonical, unify_by_email};
use crate::sql::{count, exists, jsons, one};

/// Steps from a merged profile to the one that stays.
const MAX_MERGES: usize = 20;

pub static PROPOSALS: LazyLock<Schema> = LazyLock::new(|| {
    let state = one_of(&["pending", "accepted", "rejected"]).default("pending");
    object(vec![
        ("entity_id", id().optional()),
        ("state", state),
        ("limit", number().int().min(1).max(200).default(50)),
        ("offset", number().int().min(0).default(0)),
    ])
    .strict()
});
pub static DECISION: LazyLock<Schema> = LazyLock::new(|| {
    let decision = one_of(&["accepted", "rejected"]);
    object(vec![("id", id()), ("decision", decision)]).strict()
});
static EMAIL: LazyLock<Schema> = LazyLock::new(|| string().email());

/// The same conditions for the lists and for the counts, so that both speak of the same work.
struct Pending {
    facts: String,
    people: String,
    sources: String,
}

impl Pending {
    fn new(scope: &Scope) -> Self {
        let visible = scope.entity("e.id");
        Self {
            facts: format!(
                "{visible} AND e.kind='fact' AND COALESCE(e.data->>'category','') NOT IN \
                 ('person_duplicate','identity_match')"
            ),
            people: format!(
                "{visible} AND e.kind='person' AND e.data->>'merged_into' IS NULL AND \
                 (COALESCE(e.data->>'identity_status','unresolved')='unresolved' OR \
                 NULLIF(e.data->>'email','') IS NULL)"
            ),
            sources: format!(
                "{visible} AND e.kind IN ('meeting','document','message','issue','note') AND NOT \
                 EXISTS(SELECT 1 FROM links l WHERE l.from_id=e.id AND l.type='project') AND NOT \
                 EXISTS(SELECT 1 FROM entities ps WHERE ps.kind='fact' AND \
                 ps.data->>'category'='project_match' AND ps.data->>'review_state'='pending' AND \
                 ps.data->>'source_entity_id'=e.id)"
            ),
        }
    }
}

const TO_REVIEW: &str = "e.data->>'review_state'='pending'";
const STALE: &str = "e.data->>'stale' IN (1,'true') AND COALESCE(e.data->>'review_state','')<>\
                     'pending'";

fn page(input: &Value) -> [Param; 2] {
    ["limit", "offset"].map(|key| input[key].as_f64().into())
}

pub fn pending(sql: &Transaction<'_>, input: &Value, scope: &Scope) -> Result<JsValue> {
    let Pending {
        facts,
        people,
        sources,
    } = Pending::new(scope);
    let facts = format!("{facts} AND ({TO_REVIEW} OR ({STALE}))");
    let rows = |condition: &str| -> Result<Vec<JsValue>> {
        let query = format!(
            "SELECT e.* FROM entities e WHERE {condition} ORDER BY e.updated_at DESC LIMIT $1 \
             OFFSET $2"
        );
        match jsons(&sql.query(&query, &page(input))?)? {
            JsValue::Array(rows) => Ok(rows),
            _ => Ok(Vec::new()),
        }
    };
    let (facts, people, sources) = (rows(&facts)?, rows(&people)?, rows(&sources)?);
    let items = [facts.clone(), people.clone(), sources.clone()].concat();
    Ok(value([
        ("items", JsValue::Array(items)),
        ("facts", JsValue::Array(facts)),
        ("people", JsValue::Array(people)),
        ("sources", JsValue::Array(sources)),
    ]))
}

/// The counts alone, for the start page. `connections` is whether that module is on.
pub fn summary(sql: &Transaction<'_>, scope: &Scope, connections: bool) -> Result<JsValue> {
    let pending = Pending::new(scope);
    let visible = scope.entity("e.id");
    let total = |query: String| -> Result<JsValue> {
        let row = one(sql, &query, &[])?;
        Ok(JsValue::Number(count(row.as_ref(), "total")))
    };
    let entities = |condition: &str| {
        total(format!(
            "SELECT count(*) AS total FROM entities e WHERE {condition}"
        ))
    };
    let proposals = |category: &str| {
        entities(&format!(
            "e.kind='fact' AND {visible} AND e.data->>'category'='{category}' AND {TO_REVIEW}"
        ))
    };
    let suggestions = total(format!(
        "SELECT count(*) AS total FROM entities e JOIN entities src ON \
         src.id=e.data->>'source_entity_id' WHERE {} AND {} AND e.kind='fact' AND \
         e.data->>'category'='project_match' AND {TO_REVIEW}",
        scope.entity("src.id"),
        scope.project("e.data->>'candidate_project_id'"),
    ))?;
    // Each half has an index that covers it.
    let half = |index: &str, state: &str| {
        let facts = &pending.facts;
        format!("(SELECT count(*) FROM entities e INDEXED BY {index} WHERE {facts} AND {state})")
    };
    let facts = total(format!(
        "SELECT {}+{} AS total",
        half("entities_fact_pending_cover", TO_REVIEW),
        half("entities_fact_stale_cover", STALE),
    ))?;
    let failing = match connections {
        true => total(
            "SELECT count(*) AS total FROM connectors WHERE enabled=1 AND last_error IS NOT NULL"
                .to_owned(),
        )?,
        false => js(0),
    };
    Ok(value([
        ("duplicates", proposals("person_duplicate")?),
        ("identities", proposals("identity_match")?),
        ("suggestions", suggestions),
        ("facts", facts),
        ("unresolved_people", entities(&pending.people)?),
        ("unassigned_sources", entities(&pending.sources)?),
        ("failing_connectors", failing),
    ]))
}

/// The activity of a project, with its contracts when it has some.
pub fn timeline(sql: &Transaction<'_>, input: &Value, scope: &Scope) -> Result<JsValue> {
    let listed = serde_json::from_value(input.clone()).map_err(|_| ContractError::internal())?;
    let mut activity = Data::new(Some(&listing::list(sql, &listed, scope)?));
    let project = one(
        sql,
        "SELECT data->'notion_contracts' AS \"contracts:json\" FROM entities WHERE id=$1 AND \
         kind='project'",
        &[input["project_id"].as_str().into()],
    )?;
    let contracts = project
        .as_ref()
        .map_or(Ok(None), |row| row.json("contracts"))?;
    if let Some(contracts) = contracts.filter(|contracts| truthy(Some(contracts))) {
        activity.put("contracts".into(), contracts.clone());
    }
    Ok(activity.into_value())
}

fn proposals(
    sql: &Transaction<'_>,
    input: &Value,
    condition: &str,
    order: &str,
) -> Result<JsValue> {
    let mut params = vec![
        input["state"].as_str().into(),
        input["entity_id"].as_str().into(),
    ];
    let total = format!("SELECT count(*) AS total FROM entities e WHERE {condition}");
    let total = count(one(sql, &total, &params)?.as_ref(), "total");
    params.extend(page(input));
    let items =
        format!("SELECT e.* FROM entities e WHERE {condition} ORDER BY {order} LIMIT $3 OFFSET $4");
    Ok(value([
        ("items", jsons(&sql.query(&items, &params)?)?),
        ("total", JsValue::Number(total)),
    ]))
}

pub fn duplicates(sql: &Transaction<'_>, input: &Value) -> Result<JsValue> {
    proposals(
        sql,
        input,
        "e.kind='fact' AND e.data->>'category'='person_duplicate' AND \
         e.data->>'review_state'=$1 AND ($2 IS NULL OR e.data->>'from_id'=$2 OR \
         e.data->>'into_id'=$2)",
        "CASE e.data->>'confidence' WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 \
         END,e.created_at DESC",
    )
}

pub fn identities(sql: &Transaction<'_>, input: &Value) -> Result<JsValue> {
    proposals(
        sql,
        input,
        "e.kind='fact' AND e.data->>'category'='identity_match' AND e.data->>'review_state'=$1 AND \
         ($2 IS NULL OR e.data->>'speaker_id'=$2 OR EXISTS(SELECT 1 FROM links l WHERE \
         l.from_id=e.id AND l.to_id=$2 AND l.type='derived_from'))",
        "e.created_at DESC",
    )
}

fn settle(
    sql: &Transaction<'_>,
    proposal: &str,
    decision: &str,
    actor: &str,
    applied: Option<&str>,
) -> Result<()> {
    sql.query(
        "UPDATE entities SET data=jsonb_merge(data,json_object('review_state',$2,'reviewed_by',$3,\
         'applied',$4)),updated_at=now() WHERE id=$1",
        &[
            proposal.into(),
            decision.into(),
            actor.into(),
            applied.into(),
        ],
    )?;
    Ok(())
}

/// The proposal, and whether it already has this decision.
fn undecided(
    sql: &Transaction<'_>,
    proposal: &str,
    category: &str,
    foreign: &str,
    decision: &str,
) -> Result<(Entity, bool)> {
    let proposal = require_entity(sql, proposal, Some("fact"))?;
    let is = |key: &str, value: &str| proposal.data.string(key).as_deref() == Some(value);
    check(is("category", category), foreign, 422)?;
    let decided = is("review_state", decision);
    let open = decided || is("review_state", "pending");
    check(open, "La propuesta ya fue revisada", 409)?;
    Ok((proposal, decided))
}

pub fn review_duplicate(
    sql: &Transaction<'_>,
    id: &str,
    decision: &str,
    actor: &str,
) -> Result<JsValue> {
    let foreign = "La propuesta no corresponde a un duplicado";
    let (proposal, decided) = undecided(sql, id, "person_duplicate", foreign, decision)?;
    let named = |key: &str| proposal.data.string(key).unwrap_or_default();
    let mut person = named("into_id");
    let accepted = decision == "accepted";
    if !decided {
        if accepted {
            let into = resolve_canonical(sql, &person)?;
            let from = require_entity(sql, &named("from_id"), Some("person"))?;
            let message = "Uno de los perfiles ya fue unificado; recargá la propuesta";
            check(!from.data.truthy("merged_into"), message, 409)?;
            merge_people(sql, &from.id, &into.id, actor, "duplicate_confirmed")?;
            person = into.id;
        }
        settle(sql, id, decision, actor, accepted.then_some("merged"))?;
        let after = value([("decision", js(decision))]);
        note(sql, id, "duplicate.reviewed", actor, after)?;
    }
    Ok(value([("reviewed", js(true)), ("person_id", js(person))]))
}

/// Whether the email is still in one of the places it was taken from.
fn candidate_exists(sql: &Transaction<'_>, origins: Option<&JsValue>, email: &str) -> Result<bool> {
    let Some(JsValue::Array(origins)) = origins else {
        return Ok(false);
    };
    let has_email = |value: Option<&JsValue>| {
        let own = text_of(value);
        own.is_some_and(|own| lower(&own) == email)
    };
    let entity = |id: Option<String>| -> Result<Option<Entity>> {
        let query = "SELECT * FROM entities WHERE id=$1";
        let found = find(sql, query, &[id.unwrap_or_default().into()])?;
        Ok(found.into_iter().next())
    };
    for origin in origins {
        let mut current = entity(text_of(origin.get("entity_id")))?;
        for _ in 0..MAX_MERGES {
            let merged = current.as_ref().filter(|current| current.kind == "person");
            let Some(into) = merged.and_then(|person| person.data.string("merged_into")) else {
                break;
            };
            current = entity(Some(into))?;
        }
        let Some(current) = current else {
            continue;
        };
        let found = match (
            text_of(origin.get("kind")).as_deref(),
            current.kind.as_str(),
        ) {
            (Some("known_person"), "person") => has_email(current.data.get("email")),
            (Some("calendar_invitee"), "event") => match current.data.get("attendees") {
                Some(JsValue::Array(people)) => {
                    people.iter().any(|person| has_email(person.get("email")))
                }
                _ => false,
            },
            _ => false,
        };
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Gives the email of the proposal to who spoke, and folds that profile into the one that already
/// had it. Returns the profile that stays, when it is another one.
fn confirm_identity(
    sql: &Transaction<'_>,
    proposal: &Entity,
    actor: &str,
    automatic: bool,
) -> Result<Option<String>> {
    let named = |key: &str| proposal.data.string(key).unwrap_or_default();
    let message = "La evidencia cambió; revisá la versión actual antes de confirmar";
    check(!proposal.data.truthy("stale"), message, 409)?;
    let query = "SELECT 1 FROM sources WHERE current_version_id=$1";
    let current = exists(sql, query, &[named("source_version").into()])?;
    let message = "La propuesta corresponde a una versión histórica";
    check(current, message, 409)?;

    let person = require_entity(sql, &named("speaker_id"), Some("person"))?;
    let candidate = proposal.data.get("candidate");
    let email = candidate.and_then(|candidate| candidate.get("email"));
    let email = EMAIL.parse(email.map(JsValue::to_serde).as_ref())?;
    let email = lower(email.as_str().unwrap_or_default()).into_owned();
    let own = person.data.string("email").unwrap_or_default();
    let untouched = !person.data.truthy("merged_into")
        && (own.is_empty() || own == email)
        && !person.data.truthy("manual_email");
    let message = "La identidad fue corregida; recargá antes de aplicar otra propuesta";
    check(untouched, message, 409)?;
    let spoke = exists(
        sql,
        "SELECT 1 FROM evidence ev JOIN fragments f ON f.id=ev.fragment_id WHERE ev.entity_id=$1 \
         AND f.speaker_id=$2",
        &[proposal.id.as_str().into(), person.id.as_str().into()],
    )?;
    let message = "El hablante de la evidencia fue corregido; la propuesta debe revisarse";
    check(spoke, message, 409)?;
    let origins = candidate.and_then(|candidate| candidate.get("origins"));
    let exists = candidate_exists(sql, origins, &email)?;
    let message = "El correo candidato cambió o ya no existe en las fuentes";
    check(exists, message, 409)?;
    if automatic {
        let known = find(
            sql,
            "SELECT * FROM entities WHERE kind='person' AND id<>$1 AND lower(data->>'email')=$2 \
             AND data->>'merged_into' IS NULL AND \
             COALESCE(data->>'email_status','')<>'inferred' ORDER BY id",
            &[person.id.as_str().into(), email.as_str().into()],
        )?;
        for other in &known {
            let message = format!(
                "Los nombres «{}» y «{}» no coinciden; requiere revisión humana",
                person.title, other.title
            );
            check(names_compatible(&person.title, &other.title), &message, 409)?;
        }
    }

    let mut data = person.data.clone();
    data.set("email", email.as_str());
    data.set("email_status", "verified");
    data.set("identity_status", "verified");
    data.set("confirmed_proposal", proposal.id.as_str());
    data.set("manual_email", !automatic);
    let source = match automatic {
        true => "ai_auto_confirmed",
        false => "manual_confirmation_of_ai",
    };
    data.set("email_source", source);
    if !automatic {
        data.set("identity_verified", true);
    }
    let own: Param = person.id.as_str().into();
    let query = "UPDATE entities SET data=$2,updated_at=now() WHERE id=$1";
    sql.query(query, &[own.clone(), Param::from(&data)])?;
    let query = "UPDATE identities SET email=$2 WHERE person_id=$1";
    sql.query(query, &[own, email.into()])?;
    let (before, after) = (person.data.into_value(), data.into_value());
    audit(sql, &person.id, "identity.confirmed", actor, before, after)?;
    let reason = match automatic {
        true => "ai_high_confidence",
        false => "identity_confirmed",
    };
    let unified = unify_by_email(sql, &person.id, actor, reason, !automatic)?;
    Ok(Some(unified.person_id).filter(|stays| *stays != person.id))
}

/// To accept is to say that who speaks is that email. `automatic` when no person decides, and then
/// a known profile with another name stops it.
pub fn review_identity(
    sql: &Transaction<'_>,
    id: &str,
    decision: &str,
    actor: &str,
    automatic: bool,
) -> Result<JsValue> {
    let foreign = "La propuesta no corresponde a una identidad";
    let (proposal, decided) = undecided(sql, id, "identity_match", foreign, decision)?;
    let accepted = decision == "accepted";
    let mut merged = None;
    if !decided {
        if accepted {
            merged = confirm_identity(sql, &proposal, actor, automatic)?;
        }
        let applied = match &merged {
            Some(_) => "merged",
            None => "email",
        };
        let applied = accepted.then_some(applied);
        settle(sql, id, decision, actor, applied)?;
        let after = value([
            ("decision", js(decision)),
            ("automatic", js(automatic)),
            ("applied", js(applied)),
            ("merged_into", js(merged.clone())),
        ]);
        note(sql, id, "identity.reviewed", actor, after)?;
    }
    let speaker = proposal.data.string("speaker_id");
    let mut answer = Data::default();
    answer.set("reviewed", true);
    answer.set("person_id", merged.clone().or(speaker));
    if let Some(merged) = merged {
        answer.set("merged_into", merged);
    }
    Ok(answer.into_value())
}
