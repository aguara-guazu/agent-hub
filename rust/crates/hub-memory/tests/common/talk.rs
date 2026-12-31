//! Steps that agents take in the chat, here and in 1.0.3, and how their answers are compared.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use hub_js::{JsValue, stringify};
use hub_memory::agents::chat::Chat;
use hub_memory::agents::leadership::Actor;
use hub_memory::agents::sessions::Event;
use hub_memory::sql::jsons;
use hub_memory::{AgentContext, Error};
use regress::Regex;
use serde_json::{Value, json};

pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new(name: &str) -> Self {
        let id = hub_memory::data::new_id();
        let folder = std::env::temp_dir().join(format!("hub-chat-{name}-{id}"));
        std::fs::create_dir_all(&folder).unwrap();
        // The temporary folder is behind a link on macOS.
        Self(hub_js::path::realpath_promises(&folder).unwrap())
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Agents that use the chat, and what was kept of the answers.
pub struct Talk {
    pub chat: Chat,
    pub agents: Value,
    pub kept: HashMap<String, Value>,
}

impl Talk {
    pub async fn sql(&self, query: String) -> Result<Vec<JsValue>, Error> {
        let rows = self
            .chat
            .write(move |room| jsons(&room.sql.query(&query, &[])?));
        let JsValue::Array(rows) = rows.await? else {
            panic!()
        };
        Ok(rows)
    }

    pub async fn lookup(&self, reference: &str) -> Value {
        if let Some(query) = reference.strip_prefix("@sql:") {
            let rows = self.sql(query.to_owned()).await.unwrap();
            let Some(JsValue::Object(row)) = rows.first() else {
                return Value::Null;
            };
            return row[0].1.to_serde();
        }
        let mut parts = reference[1..].split('.');
        let kept = self.kept.get(parts.next().unwrap());
        let start = kept.cloned().unwrap_or(Value::Null);
        parts.fold(start, |value, part| match part.parse::<usize>() {
            Ok(at) => value[at].clone(),
            Err(_) => value[part].clone(),
        })
    }

    pub async fn fill(&self, value: &Value) -> Value {
        match value {
            Value::String(text) if text.starts_with('@') => self.lookup(text).await,
            Value::Array(items) => {
                let mut filled = Vec::new();
                for item in items {
                    filled.push(Box::pin(self.fill(item)).await);
                }
                Value::Array(filled)
            }
            Value::Object(fields) => {
                let mut filled = serde_json::Map::new();
                for (key, item) in fields {
                    let value = Box::pin(self.fill(item)).await;
                    // What is not there is not asked for.
                    if !(value.is_null() && item.is_string() && key != "expected_leader_id") {
                        filled.insert(key.clone(), value);
                    }
                }
                Value::Object(filled)
            }
            other => other.clone(),
        }
    }

    pub fn agent(&self, name: &Value) -> Option<AgentContext> {
        let agent = self.agents.get(name.as_str()?)?;
        let text = |key: &str| agent[key].as_str().map(str::to_owned);
        Some(AgentContext {
            agent_id: text("agent_id")?,
            cli_kind: text("cli_kind")?,
            client: text("client")?,
            session_id: text("session_id")?,
            cwd: text("cwd"),
            orca_workspace_id: text("orca_workspace_id"),
        })
    }

    pub async fn does(&self, agent: &str, operation: &str, input: Value) -> Value {
        let asked = [json!(agent), json!(operation), input];
        self.run("call", &asked).await.unwrap().to_serde()
    }

    pub async fn run(&self, name: &str, args: &[Value]) -> Result<JsValue, Error> {
        let text = |at: usize| args.get(at).and_then(Value::as_str).map(str::to_owned);
        let input = args.first().cloned().unwrap_or(Value::Null);
        Ok(match name {
            "call" => {
                let (operation, raw) = (text(1).unwrap(), args.get(2).map(JsValue::from));
                let agent = self.agent(&args[0]);
                let asked = self.chat.call(&operation, raw.as_ref(), agent.as_ref());
                asked.await?
            }
            "hook" => {
                let of = |key: &str| args[1][key].as_str().map(str::to_owned);
                let event = Event {
                    key: of("session_key").unwrap(),
                    native: of("native_id").unwrap(),
                    name: of("event").unwrap(),
                    at: of("at").unwrap(),
                    turn: of("turn_id"),
                    process: args[1]["process_id"].as_f64(),
                    process_started: of("process_started"),
                    transport: of("transport"),
                    model: of("model"),
                    source: of("source"),
                };
                let agent = self.agent(&args[0]).unwrap();
                let told = self.chat.lifecycle(&agent, event).await?.told;
                let names = ["session", "channel", "team", "pending"];
                let told = names.map(|name| Some((name.into(), told.get(name)?.clone())));
                JsValue::Object(told.into_iter().flatten().collect())
            }
            "managed" => {
                let [session, event, at] = [0, 1, 2].map(|at| text(at).unwrap_or_default());
                let turn = text(3);
                let moved = self
                    .chat
                    .write(move |room| room.managed(&session, &event, &at, turn.as_deref()));
                if moved.await? {
                    self.chat.changed();
                }
                JsValue::Null
            }
            "remove" => {
                let user = text(1).unwrap();
                let removed = self
                    .chat
                    .write(move |room| room.delete_channel(&input, Actor::Person(&user)));
                let removed = removed.await?.0;
                self.chat.changed();
                removed
            }
            "restore" => {
                let id = text(0).unwrap_or_default();
                let restored = self.chat.write(move |room| room.restore_channel(&id));
                let restored = restored.await?;
                self.chat.changed();
                restored
            }
            "designate" => {
                let user = text(1).unwrap();
                let named = self.chat.write(move |room| room.designate(&input, &user));
                let named = named.await?.0;
                self.chat.changed();
                named
            }
            "kick" => {
                let user = text(1).unwrap();
                let kicked = self
                    .chat
                    .write(move |room| room.kick(&input, Actor::Person(&user)));
                let kicked = kicked.await?;
                self.chat.changed();
                kicked
            }
            "sql" => {
                self.sql(text(0).unwrap()).await?;
                JsValue::Null
            }
            "rows" => JsValue::Array(self.sql(text(0).unwrap()).await?),
            _ => panic!("{name}"),
        })
    }
}

/// How many arguments a step has before the name its answer is kept with.
pub fn arguments(name: &str) -> usize {
    match name {
        "call" => 3,
        "managed" => 4,
        "hook" | "remove" | "designate" | "kick" | "wait" => 2,
        _ => 1,
    }
}

/// Without what is different in every run: the instants of this year, and the ids and hashes by
/// their order of appearance.
pub fn plain(answers: Vec<String>) -> Vec<String> {
    static VARIABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?<time>202[6-9]-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3,6}Z)",
            r#"|(?<age>(?<="(?:silent|inactive|offline|duration)_ms":)\d+)"#,
            // Both are written at once, in the same millisecond or in the next one.
            r#"|(?<sign>(?<="source":")(?:lease|last_seen)(?="))"#,
            r#"|(?<why>,"why":"(?:[^"\\]|\\.)*")"#,
            r"|(?<id>[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12})",
            r"|(?<hash>[0-9a-f]{64}|(?<=interhub:)[0-9a-f]{40}",
            // It is of who leads, whose id is different.
            r#"|(?<="leader_id":"[^{}]*"linked_team":(?:null|\{[^{}]*\}),"guidance_version":")[0-9a-f]{16})"#,
        ))
        .unwrap()
    });
    let mut known: HashMap<String, usize> = HashMap::new();
    let mut clean = |text: &str, learn: bool| {
        let (mut clean, mut end) = (String::new(), 0);
        for found in VARIABLE.find_iter(text) {
            clean.push_str(&text[end..found.start()]);
            end = found.end();
            let value = &text[found.range()];
            if found.named_group("time").is_some() {
                clean.push_str("TIME");
            } else if found.named_group("sign").is_some() {
                clean.push_str("SIGN");
            } else if found.named_group("age").is_some() {
                // The two sides do not run at the same instant.
                clean.push_str(&(value.parse::<u64>().unwrap() / 60_000).to_string());
            } else if found.named_group("why").is_some() {
                if std::env::var_os("CHAT_TRACE").is_some() {
                    eprintln!("{value}");
                }
            } else {
                let next = known.len();
                let number = match known.get(value) {
                    Some(number) => number.to_string(),
                    None if learn => {
                        known.insert(value.to_owned(), next);
                        next.to_string()
                    }
                    None => "?".to_owned(),
                };
                clean.push_str(&format!("ID{number}"));
            }
        }
        clean + &text[end..]
    };
    let mut plain = Vec::new();
    for answer in answers {
        if !answer.starts_with("[[[") {
            plain.push(clean(&answer, true));
            continue;
        }
        // What a round does at once has the order of ids that nobody chose.
        let Ok(JsValue::Array(parts)) = hub_js::parse(&answer) else {
            panic!()
        };
        let JsValue::Array(lists) = &parts[0] else {
            panic!()
        };
        let mut told = Vec::new();
        for list in lists {
            let JsValue::Array(items) = list else {
                panic!()
            };
            let mut items: Vec<String> = items.iter().map(stringify).collect();
            items.sort_by_cached_key(|item| clean(item, false));
            told.push(
                items
                    .iter()
                    .map(|item| clean(item, true))
                    .collect::<Vec<_>>(),
            );
        }
        plain.push(json!([told, parts[1].to_serde()]).to_string());
    }
    plain
}

pub const TABLES: [&str; 19] = [
    "chat_authority_events",
    "chat_channels",
    "chat_deliveries",
    "chat_messages",
    "chat_read_grants",
    "chat_read_receipts",
    "chat_read_requests",
    "chat_sessions",
    "chat_status_notices",
    "chat_team_events",
    "chat_team_members",
    "chat_team_plans",
    "chat_threads",
    "chat_turn_alerts",
    "chat_turns",
    "chat_work_events",
    "chat_work_state",
    "interhub_local_agents",
    "usage_quota_notices",
];

pub fn tables() -> Vec<Value> {
    let table = |table| {
        let order = match table {
            "chat_status_notices" => "created_at,rowid",
            _ => "rowid",
        };
        json!(["rows", format!("SELECT * FROM {table} ORDER BY {order}")])
    };
    TABLES.into_iter().map(table).collect()
}

pub fn git(folder: &Path, arguments: &[&str]) {
    let mut git = Command::new("git");
    git.arg("-C").arg(folder).args(arguments);
    let done = git.env("GIT_CONFIG_GLOBAL", "").output().unwrap();
    assert!(done.status.success(), "{done:?}");
}
