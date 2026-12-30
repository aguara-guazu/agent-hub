//! The shared projects against `sharing/` of 1.0.3, over synthetic memories.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use common::{AllOn, context, fixtures, repository};
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsValue, parse};
use hub_memory::sharing::projects::{Book, Imported};
use hub_memory::sql::{read, write};
use hub_memory::{Context, Error, Signals};
use hub_store::{Param, Secret, Transaction};
use serde_json::{Value, json};

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

fn scratch(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("hub-{name}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&directory).unwrap();
    // The reference compares folders by their text.
    directory.canonicalize().unwrap()
}

fn node(arguments: &[&Path]) -> Vec<u8> {
    let output = Command::new("node")
        .arg(fixtures().join("sharing-reference.mjs"))
        .args(arguments)
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    output.stdout
}

/// A memory of one person, as the reference seeds it.
fn memory(directory: &Path, empty: &Path, seed: &str, name: &str) -> Context {
    fs::create_dir_all(directory).unwrap();
    fs::copy(
        empty.join("memory-v1.sqlite"),
        directory.join("memory-v1.sqlite"),
    )
    .unwrap();
    let context = context(directory, Arc::new(AllOn), Arc::new(Quiet));
    let stored = Secret::new(JsValue::from(&json!({ "seed": seed, "name": name })));
    context.vault.save("sharing-identity", &stored).unwrap();
    context
}

fn summary(sql: &Transaction<'_>) -> Result<Value, Error> {
    let projects = sql.query(
        "SELECT p.id,p.conflict,v.document AS policy FROM shared_projects p JOIN shared_policies v \
         ON v.hash=p.policy_hash ORDER BY p.id",
        &[],
    )?;
    let projects: Vec<Value> = projects
        .iter()
        .map(|row| {
            let policy = row.json("policy").unwrap().unwrap().to_serde();
            let size = |key: &str| policy[key].as_array().unwrap().len();
            let entries = |key: &str| policy[key].as_object().unwrap().len();
            let mut members: Vec<Value> = policy["members"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| {
                    json!([
                        m["identity"]["name"],
                        m["role"],
                        m["invite"],
                        m["revoked"],
                        m["expires_at"].is_null()
                    ])
                })
                .collect();
            members.sort_by_key(ToString::to_string);
            json!({
                "id": row.text("id"),
                "conflict": row.text("conflict"),
                "revision": policy["revision"],
                "history": policy["history"],
                "supersedes": size("supersedes"),
                "members": members,
                "wrapped": entries("keys"),
                "recovery": entries("recovery_keys"),
            })
        })
        .collect();
    let policies = sql.query("SELECT count(*) AS n FROM shared_policies", &[])?;
    let entities = sql.query("SELECT id,title,data FROM entities ORDER BY id", &[])?;
    let entities: Vec<Value> = entities
        .iter()
        .map(|row| {
            let data = row.json("data").unwrap().unwrap().to_serde();
            json!({ "id": row.text("id"), "title": row.text("title"), "data": data })
        })
        .collect();
    Ok(json!({
        "projects": projects,
        "policies": policies[0].number("n").unwrap() as u64,
        "entities": entities,
    }))
}

fn text(step: &JsValue, key: &str) -> String {
    step.get(key)
        .and_then(JsValue::as_str_units)
        .map_or_else(String::new, |t| t.to_string_lossy())
}

fn optional(step: &JsValue, key: &str) -> Option<String> {
    step.get(key).map(|_| text(step, key))
}

fn flag(step: &JsValue, key: &str) -> bool {
    step.get(key) == Some(&JsValue::Bool(true))
}

fn identity(value: &JsValue) -> InterhubPeerIdentity {
    InterhubPeerIdentity {
        id: text(value, "id"),
        signing: text(value, "signing"),
        encryption: text(value, "encryption"),
        name: text(value, "name"),
    }
}

/// The result of a step before its commit; an import that diverged commits and then fails.
enum Done {
    Value(JsValue),
    Import(Imported),
}

fn apply(book: &Book<'_, '_>, step: &JsValue) -> Result<Done, Error> {
    let value = |value: Value| Ok(Done::Value(JsValue::from(&value)));
    if let Some(event) = step.get("event") {
        book.sql.query(
            "INSERT INTO shared_events(id,project_id,document) VALUES($1,$2,'{}')",
            &[text(event, "id").into(), text(event, "project").into()],
        )?;
        return value(json!(true));
    }
    if let Some(packet) = step.get("import") {
        return book.import(packet, false).map(Done::Import);
    }
    if let Some(raw) = step.get("accept") {
        let (folder, phrase) = (optional(step, "folder"), optional(step, "phrase"));
        let done = book.accept_invitation(raw, folder.as_deref(), phrase.as_deref(), "user");
        return done.map(Done::Import);
    }
    if let Some(change) = step.get("change") {
        let to = identity(change.get("to").unwrap());
        let (role, invite) = (text(change, "role"), flag(change, "invite"));
        book.change_member(
            &text(change, "project"),
            &to,
            &role,
            invite,
            flag(change, "revoke"),
        )?;
        return value(json!(true));
    }
    if let Some(renew) = step.get("renew") {
        let renewed = book.renew(&text(renew, "project"), &text(renew, "hub"))?;
        return value(json!(renewed));
    }
    if let Some(recover) = step.get("recover") {
        let done = book.recover(&text(recover, "project"), &text(recover, "phrase"))?;
        return Ok(Done::Value(done));
    }
    if step.get("phrase").is_some() {
        let phrase = book.recovery_phrase(&text(step, "phrase"))?;
        return value(json!(text(&phrase, "recovery_phrase").split(' ').count()));
    }
    if let Some(member) = step.get("member") {
        let found = book.member(&text(member, "project"), flag(member, "write"))?;
        return value(json!(text(&found.member, "role")));
    }
    if step.get("create").is_some() {
        let made = book.create(&text(step, "create"))?;
        return value(json!({
            "project_id": text(&made, "project_id"),
            "words": text(&made, "recovery_phrase").split(' ').count(),
            "identity": made.get("identity").unwrap().to_serde(),
        }));
    }
    if step.get("rename").is_some() {
        return book.rename(&text(step, "rename")).map(Done::Value);
    }
    panic!("unknown step")
}

async fn run(context: &Context, step: JsValue) -> Value {
    let (vault, now) = (context.vault.clone(), context.clock.now_ms());
    let done = write(&context.db, move |sql| {
        let book = Book {
            sql,
            vault: &vault,
            now_ms: now,
        };
        apply(&book, &step)
    })
    .await;
    let done = done.and_then(|done| match done {
        Done::Value(value) => Ok(value),
        Done::Import(imported) => imported.answer(),
    });
    let mut answer = match done {
        Ok(value) => json!({ "ok": value.to_serde() }),
        Err(Error::Refused(error)) => json!({ "error": [error.status, error.message] }),
        Err(Error::Store(_)) => json!({ "error": [500, ""] }),
    };
    answer["state"] = read(&context.db, summary).await.unwrap();
    answer
}

async fn replay(context: &Context, item: &JsValue) -> Vec<Value> {
    let list = |key: &str| match item.get(key) {
        Some(JsValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    for entity in list("seeded") {
        let row = [
            Param::Text(text(&entity, "id")),
            Param::Text(text(&entity, "kind")),
            Param::Text(text(&entity, "title")),
            Param::Json(entity.get("data").unwrap().clone()),
        ];
        write(&context.db, move |sql| {
            let insert = "INSERT INTO entities(id,kind,title,data) VALUES($1,$2,$3,$4)";
            sql.query(insert, &row)?;
            Ok(())
        })
        .await
        .unwrap();
    }
    let mut answers = Vec::new();
    for step in list("steps") {
        answers.push(run(context, step).await);
    }
    answers
}

fn array(value: &JsValue) -> &[JsValue] {
    match value {
        JsValue::Array(items) => items,
        _ => panic!("not a list"),
    }
}

#[tokio::test]
async fn every_sequence_ends_as_in_the_shared_projects_of_1_0_3() {
    let directory = scratch("sharing");
    node(&[Path::new("build"), &directory]);
    let fixture = fs::read_to_string(directory.join("cases.json")).unwrap();
    let fixture = parse(&fixture).unwrap();
    let names = array(fixture.get("names").unwrap());
    let seeds = array(fixture.get("seeds").unwrap());
    let cases = array(fixture.get("cases").unwrap());
    let (mut steps, mut refusals, mut differences) = (0, BTreeSet::new(), Vec::new());
    for (number, case) in cases.iter().enumerate() {
        let who = match case.get("as") {
            Some(JsValue::Number(who)) => *who as usize,
            _ => panic!("no identity"),
        };
        let seed = seeds[who].as_str_units().unwrap().to_string_lossy();
        let name = names[who].as_str_units().unwrap().to_string_lossy();
        let context = memory(
            &directory.join(format!("case-{number}")),
            &directory.join("empty"),
            &seed,
            &name,
        );
        let actual = replay(&context, case).await;
        let expected = array(case.get("expected").unwrap());
        for (step, (actual, expected)) in actual.iter().zip(expected).enumerate() {
            let expected = expected.to_serde();
            steps += 1;
            if let Some(refusal) = expected.get("error") {
                refusals.insert(refusal.to_string());
            }
            if *actual != expected {
                let name = text(case, "name");
                differences.push(format!("{name}, step {step}:\n  {actual}\n  {expected}"));
            }
        }
        assert_eq!(actual.len(), expected.len());
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    eprintln!(
        "{} cases, {steps} steps, {} distinct refusals",
        cases.len(),
        refusals.len()
    );
    fs::remove_dir_all(directory).unwrap();
}

/// What Rust writes, taken by 1.0.3 under the identity it was written for.
#[tokio::test]
async fn invitations_written_here_are_accepted_by_1_0_3() {
    let directory = scratch("sharing-back");
    node(&[Path::new("build"), &directory]);
    let fixture = fs::read_to_string(directory.join("cases.json")).unwrap();
    let fixture = parse(&fixture).unwrap();
    let project = text(&fixture, "project");
    let seeds = array(fixture.get("seeds").unwrap());
    let people: Vec<InterhubPeerIdentity> = array(fixture.get("people").unwrap())
        .iter()
        .map(identity)
        .collect();
    let seed = seeds[0].as_str_units().unwrap().to_string_lossy();
    let context = memory(
        &directory.join("owner"),
        &directory.join("empty"),
        &seed,
        "owner",
    );
    let (vault, now) = (context.vault.clone(), context.clock.now_ms());
    let id = project.clone();
    let (packets, phrase) = write(&context.db, move |sql| {
        let book = Book {
            sql,
            vault: &vault,
            now_ms: now,
        };
        sql.query(
            "INSERT INTO entities(id,kind,title,data) VALUES($1,'project','Written here','{}')",
            &[id.as_str().into()],
        )?;
        let made = book.create(&id)?;
        let phrase = text(&made, "recovery_phrase");
        let first = book.invitation(&id)?;
        let second = book.change_member(&id, &people[1], "maintainer", true, false)?;
        let third = book.change_member(&id, &people[2], "reader", false, false)?;
        let fourth = book.change_member(&id, &people[1], "maintainer", false, true)?;
        book.recover(&id, &phrase)?;
        let fifth = book.invitation(&id)?;
        Ok((vec![first, second, third, fourth, fifth], phrase))
    })
    .await
    .unwrap();
    let steps = |packets: &[JsValue]| -> Vec<Value> {
        let import = |packet: &JsValue| json!({ "import": packet.to_serde() });
        packets.iter().map(import).collect()
    };
    let mut owner = steps(&packets);
    owner.push(json!({ "phrase": project }));
    let mut reader = steps(&packets[2..]);
    reader.push(json!({ "member": { "project": project, "write": false } }));
    let folder = directory.join("folders/free");
    let stranger = vec![
        json!({ "accept": packets[4].to_serde(), "folder": folder, "phrase": phrase }),
        json!({ "member": { "project": project, "write": true } }),
    ];
    let cases = json!([
        { "as": 0, "steps": owner },
        { "as": 2, "steps": reader },
        { "as": 4, "steps": stranger },
    ]);
    let file = directory.join("back.json");
    fs::write(&file, cases.to_string()).unwrap();
    let answers: Value = serde_json::from_slice(&node(&[Path::new("accept"), &file])).unwrap();
    for (case, answers) in answers.as_array().unwrap().iter().enumerate() {
        for (step, answer) in answers.as_array().unwrap().iter().enumerate() {
            assert!(
                answer.get("error").is_none(),
                "case {case}, step {step}: {answer}"
            );
        }
    }
    assert_eq!(answers[0][5]["ok"], 24);
    assert_eq!(answers[1][3]["ok"], "reader");
    assert_eq!(answers[2][1]["ok"], "owner");
    fs::remove_dir_all(directory).unwrap();
}
