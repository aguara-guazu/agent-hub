//! The shared projects against `sharing/` of 1.0.3, over synthetic memories.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{AllOn, context, fixtures, repository};
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsValue, parse};
use hub_memory::sharing::events::{Message, Page};
use hub_memory::sharing::projects::{Book, Imported};
use hub_memory::sql::{read, write};
use hub_memory::{AgentContext, Context, Error, Signals};
use hub_store::sequences;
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
    script("sharing-reference.mjs", arguments)
}

fn script(name: &str, arguments: &[&Path]) -> Vec<u8> {
    let output = Command::new("node")
        .arg(fixtures().join(name))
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
    // Accepted difference: a phrase outside the word list is refused here with its reason, where
    // 1.0.3 answers 500.
    let unlisted = json!([422, "Frase de recuperación inválida"]);
    let mut accepted = 0;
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
            let mut expected = expected.to_serde();
            steps += 1;
            if actual["error"] == unlisted && expected["error"] == json!([500, ""]) {
                expected["error"] = unlisted.clone();
                accepted += 1;
            }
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
    assert_eq!(accepted, 1);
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

fn agent(value: Option<&JsValue>) -> Option<AgentContext> {
    let value = value.filter(|value| **value != JsValue::Null)?;
    Some(AgentContext {
        agent_id: text(value, "agent_id"),
        cli_kind: text(value, "cli_kind"),
        client: text(value, "client"),
        session_id: text(value, "session_id"),
        cwd: None,
        orca_workspace_id: None,
    })
}

fn number(value: &JsValue, key: &str) -> usize {
    match value.get(key) {
        Some(JsValue::Number(number)) => *number as usize,
        _ => panic!("no number"),
    }
}

fn present(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .filter(|value| **value != JsValue::Null)
        .map(|_| text(value, key))
}

/// One step of a log, answered as the reference answers it.
fn log_step(book: &Book<'_, '_>, project: &str, step: &JsValue) -> Result<Value, Error> {
    if let Some(packet) = step.get("import") {
        return Ok(book.import(packet, false)?.answer()?.to_serde());
    }
    if let Some(event) = step.get("receive").or_else(|| step.get("aborted")) {
        let stored = book.receive(event, &text(step, "via"), step.get("archive"))?;
        return Ok(json!({ "duplicate": !stored }));
    }
    if let Some(page) = step.get("messages") {
        let page_of = Page {
            offset: number(page, "offset"),
            limit: number(page, "limit"),
            unread_only: flag(page, "unread"),
        };
        let messages = book.messages(project, agent(page.get("agent")).as_ref(), page_of)?;
        return Ok(messages.to_serde());
    }
    if let Some(message) = step.get("message") {
        let body = text(message, "text");
        let expires_at = text(message, "expires_at");
        let to_member = present(message, "to_member");
        let to_agent = present(message, "to_agent");
        let reply_to = present(message, "reply_to");
        let message_of = Message {
            text: &body,
            expires_at: &expires_at,
            to_member: to_member.as_deref(),
            to_agent: to_agent.as_deref(),
            reply_to: reply_to.as_deref(),
        };
        let sent = book.message(project, message_of, agent(message.get("agent")).as_ref())?;
        return Ok(sent.to_serde());
    }
    if let Some(receipt) = step.get("receipt") {
        let (message, state) = (text(receipt, "message"), text(receipt, "state"));
        let who = agent(receipt.get("agent"));
        return Ok(book
            .receipt(project, &message, &state, who.as_ref())?
            .to_serde());
    }
    if step.get("notice").is_some() {
        let notice = book.notice(project, &agent(step.get("notice")).unwrap())?;
        return Ok(notice.map_or(Value::Null, |notice| notice.to_serde()));
    }
    if let Some(claim) = step.get("claim") {
        let who = agent(claim.get("agent"));
        return Ok(book
            .claim(project, &text(claim, "key"), who.as_ref())?
            .to_serde());
    }
    if let Some(range) = step.get("events") {
        let after = number(range, "after") as i64;
        let entries = book.events(project, after, number(range, "limit"))?;
        let entry = |entry: &hub_memory::sharing::events::Entry| {
            json!({
                "seq": entry.seq,
                "document": entry.document.to_serde(),
                "payload": entry.payload.to_serde(),
            })
        };
        return Ok(Value::Array(entries.iter().map(entry).collect()));
    }
    if step.get("heads").is_some() {
        let heads = book.publication_heads(project, &text(step, "heads"))?;
        let head = |head: &hub_memory::sharing::events::Head| json!({ "id": head.id, "payload": head.payload.to_serde() });
        return Ok(Value::Array(heads.iter().map(head).collect()));
    }
    if let Some(floor) = step.get("floor") {
        let stored = JsValue::from(&json!({ "local_seq": floor.to_serde() }));
        book.vault
            .save("p2p-sequence-floor", &Secret::new(stored))?;
        return Ok(json!(true));
    }
    if step.get("sql").is_some() {
        book.sql.query(&text(step, "sql"), &[])?;
        return Ok(json!(true));
    }
    if step.get("resume").is_some() {
        sequences::resume(book.sql, book.vault)?;
        return Ok(json!(true));
    }
    panic!("unknown step")
}

fn rows(sql: &Transaction<'_>, query: &str, columns: &[&str]) -> Result<Vec<Value>, Error> {
    let rows = sql.query(query, &[])?;
    Ok(rows
        .iter()
        .map(|row| {
            let cell = |name: &str| match (row.text(name), row.number(name)) {
                (Some(text), _) => json!(text),
                (None, Some(number)) => json!(number as i64),
                (None, None) => Value::Null,
            };
            Value::Object(
                columns
                    .iter()
                    .map(|name| ((*name).to_owned(), cell(name)))
                    .collect(),
            )
        })
        .collect())
}

fn reservations(directory: &Path) -> Value {
    let file = directory.join("p2p-reservations.sqlite");
    if !file.exists() {
        return Value::Null;
    }
    let database = rusqlite::Connection::open(file).unwrap();
    let table = |name: &str| -> Value {
        let query = format!("SELECT kind,seq FROM {name} ORDER BY kind,seq");
        let mut statement = database.prepare(&query).unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok(json!([row.get::<_, String>(0)?, row.get::<_, i64>(1)?]))
            })
            .unwrap();
        Value::Array(rows.map(Result::unwrap).collect())
    };
    json!({ "floors": table("floors"), "pending": table("pending"), "voided": table("voided") })
}

async fn log_state(context: &Context) -> Value {
    let mut state = read(&context.db, |sql| {
        let number = |query: &str| -> Result<Vec<Value>, Error> {
            Ok(rows(sql, query, &["seq"])?
                .iter()
                .map(|row| row["seq"].clone())
                .collect())
        };
        Ok(json!({
            "events": rows(
                sql,
                "SELECT seq,id,CAST(document AS TEXT) AS document,CAST(payload AS TEXT) AS payload,\
                 received_from FROM shared_events ORDER BY seq",
                &["seq", "id", "document", "payload", "received_from"],
            )?,
            "sequence": number("SELECT CAST(seq AS INTEGER) AS seq FROM sqlite_sequence WHERE name='shared_events'")?,
            "tracked": number("SELECT shared_events_seq AS seq FROM p2p_sequence_state")?,
            "positions": rows(
                sql,
                "SELECT signer,kind,origin_seq,at,event_id FROM p2p_signer_positions ORDER BY signer,kind",
                &["signer", "kind", "origin_seq", "at", "event_id"],
            )?,
            "voided": rows(sql, "SELECT kind,seq FROM p2p_voided ORDER BY kind,seq", &["kind", "seq"])?
                .iter()
                .map(|row| json!([row["kind"], row["seq"]]))
                .collect::<Vec<_>>(),
            "notices": rows(sql, "SELECT recipient FROM shared_notices ORDER BY recipient", &["recipient"])?,
        }))
    })
    .await
    .unwrap();
    state["reservations"] = reservations(&context.directory);
    state
}

async fn log_run(context: &Context, project: &str, step: JsValue) -> Value {
    let (vault, now) = (context.vault.clone(), context.clock.now_ms());
    let project = project.to_owned();
    let done = write(&context.db, move |sql| {
        let book = Book {
            sql,
            vault: &vault,
            now_ms: now,
        };
        let value = log_step(&book, &project, &step)?;
        if step.get("aborted").is_some() {
            return Err(Error::Store(hub_store::Error::rejected("aborted")));
        }
        Ok(value)
    })
    .await;
    let mut answer = match done {
        Ok(value) => json!({ "ok": value }),
        Err(Error::Store(hub_store::Error::Rejected { code, .. })) if code == "aborted" => {
            json!({ "ok": true })
        }
        Err(Error::Refused(error)) => json!({ "error": [error.status, error.message] }),
        Err(Error::Store(_)) => json!({ "error": [500, ""] }),
    };
    answer["state"] = log_state(context).await;
    answer
}

/// What differs by construction between two hubs that write the same contribution: its random
/// values and, with them, its id.
fn comparable(answers: &[Value], me: &str) -> Vec<String> {
    let mut masks: BTreeMap<String, String> = BTreeMap::new();
    let mut local = 0;
    for answer in answers {
        for event in answer["state"]["events"].as_array().unwrap() {
            let id = event["id"].as_str().unwrap();
            if event["received_from"] != me || masks.contains_key(id) {
                continue;
            }
            let document: Value =
                serde_json::from_str(event["document"].as_str().unwrap()).unwrap();
            if document["author"] != me {
                continue;
            }
            local += 1;
            masks.insert(id.to_owned(), format!("local-{local}"));
            let payload: Value = serde_json::from_str(event["payload"].as_str().unwrap()).unwrap();
            let mut random = vec![
                &document["created_at"],
                &document["nonce"],
                &document["signature"],
                &document["body"]["nonce"],
                &document["body"]["ciphertext"],
                &document["body"]["tag"],
            ];
            for name in ["private_body", "sender_body"] {
                random.extend([&payload[name]["enc"], &payload[name]["ciphertext"]]);
            }
            if payload["kind"] == "claim" {
                random.push(&payload["expires_at"]);
            }
            for value in random.into_iter().filter_map(Value::as_str) {
                masks.insert(value.to_owned(), "?".to_owned());
            }
        }
    }
    answers
        .iter()
        .map(|answer| {
            masks
                .iter()
                .fold(answer.to_string(), |text, (value, mask)| {
                    text.replace(value, mask)
                })
        })
        .collect()
}

#[tokio::test]
async fn the_log_of_a_project_ends_as_in_1_0_3() {
    let directory = scratch("events");
    script("events-reference.mjs", &[Path::new("build"), &directory]);
    let fixture = fs::read_to_string(directory.join("cases.json")).unwrap();
    let fixture = parse(&fixture).unwrap();
    let project = text(&fixture, "project");
    let people: Vec<InterhubPeerIdentity> = array(fixture.get("people").unwrap())
        .iter()
        .map(identity)
        .collect();
    let cases = array(fixture.get("cases").unwrap());
    let (mut steps, mut refusals, mut differences) = (0, BTreeSet::new(), Vec::new());
    for (index, case) in cases.iter().enumerate() {
        let who = number(case, "as");
        let seed = URL_SAFE_NO_PAD.encode([who as u8 + 1; 32]);
        let context = memory(
            &directory.join(format!("case-{index}")),
            &directory.join("empty"),
            &seed,
            &people[who].name,
        );
        let mut actual = Vec::new();
        for step in array(case.get("steps").unwrap()) {
            actual.push(log_run(&context, &project, step.clone()).await);
        }
        let expected: Vec<Value> = array(case.get("expected").unwrap())
            .iter()
            .map(JsValue::to_serde)
            .collect();
        assert_eq!(actual.len(), expected.len());
        for answer in &expected {
            steps += 1;
            if let Some(refusal) = answer.get("error") {
                refusals.insert(refusal.to_string());
            }
        }
        let me = &people[who].id;
        let actual = comparable(&actual, me);
        let expected = comparable(&expected, me);
        for (step, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
            if actual != expected {
                let name = text(case, "name");
                differences.push(format!("{name}, step {step}:\n  {actual}\n  {expected}"));
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    eprintln!(
        "{} cases, {steps} steps, {} distinct refusals",
        cases.len(),
        refusals.len()
    );
    fs::remove_dir_all(directory).unwrap();
}

/// Contributions written here, received and read by 1.0.3 as the member they are for.
#[tokio::test]
async fn contributions_written_here_are_read_by_1_0_3() {
    let directory = scratch("events-back");
    script("events-reference.mjs", &[Path::new("build"), &directory]);
    let fixture = fs::read_to_string(directory.join("cases.json")).unwrap();
    let fixture = parse(&fixture).unwrap();
    let project = text(&fixture, "project");
    let people: Vec<InterhubPeerIdentity> = array(fixture.get("people").unwrap())
        .iter()
        .map(identity)
        .collect();
    let team = fixture.get("team").unwrap().clone();
    let setup = array(
        array(fixture.get("cases").unwrap())[0]
            .get("steps")
            .unwrap(),
    );
    let (greeting, via) = (
        setup[1].get("receive").unwrap().clone(),
        text(&setup[1], "via"),
    );
    let seed = URL_SAFE_NO_PAD.encode([1_u8; 32]);
    let context = memory(
        &directory.join("owner"),
        &directory.join("empty"),
        &seed,
        &people[0].name,
    );
    let (vault, now) = (context.vault.clone(), context.clock.now_ms());
    let (to, id) = (people[1].id.clone(), project.clone());
    let expires_at = hub_js::iso_string(now + 3_600_000).unwrap();
    let events = write(&context.db, move |sql| {
        let book = Book {
            sql,
            vault: &vault,
            now_ms: now,
        };
        book.import(&team, false)?.answer()?;
        book.receive(&greeting, &via, None)?;
        let public = Message {
            text: "public from here",
            expires_at: &expires_at,
            to_member: None,
            to_agent: None,
            reply_to: None,
        };
        book.message(&id, public, None)?;
        let private = Message {
            text: "private from here",
            to_member: Some(&to),
            ..public
        };
        book.message(&id, private, None)?;
        book.claim(&id, "extract:9", None)?;
        book.receipt(&id, &text(&greeting, "id"), "handled", None)?;
        let mut events = vec![team];
        let entries = book.events(&id, 0, 100)?;
        events.extend(entries.into_iter().map(|entry| entry.document));
        Ok(events)
    })
    .await
    .unwrap();
    let (team, events) = events.split_first().unwrap();
    let mut steps = vec![json!({ "import": team.to_serde() })];
    let received = |event: &JsValue| json!({ "receive": event.to_serde(), "via": people[0].id });
    steps.extend(events.iter().map(received));
    steps.push(json!({ "messages": { "agent": null, "offset": 0, "limit": 10, "unread": false } }));
    steps.push(json!({ "claim": { "key": "extract:9" } }));
    let file = directory.join("back.json");
    fs::write(&file, json!([{ "as": 1, "steps": steps }]).to_string()).unwrap();
    let answers = script("events-reference.mjs", &[Path::new("accept"), &file]);
    let answers: Value = serde_json::from_slice(&answers).unwrap();
    let answers = answers[0].as_array().unwrap();
    for (step, answer) in answers.iter().enumerate() {
        assert!(answer.get("error").is_none(), "step {step}: {answer}");
    }
    let read = &answers[answers.len() - 2]["ok"]["items"];
    let texts: Vec<&str> = read
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts.len(), 3, "{read}");
    assert_eq!(texts[..2], ["private from here", "public from here"]);
    let claim = &answers[answers.len() - 1]["ok"];
    assert_eq!(claim["claimed"], false);
    assert_eq!(claim["owner"], people[0].id);
    fs::remove_dir_all(directory).unwrap();
}
