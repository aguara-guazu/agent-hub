//! The channels between hubs, with a 1.0.3 hub and between two of this ones, all on a DHT of this
//! machine only.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{context, fixtures, repository};
use hub_contracts::modules::ModuleId;
use hub_js::JsValue;
use hub_memory::agents::archive::Timing;
use hub_memory::agents::chat::Chat;
use hub_memory::caller::{AgentContext, Caller as Asking};
use hub_memory::cancel::Cancel;
use hub_memory::interhub::{Caller, Interhub};
use hub_memory::jobs::Wake;
use hub_memory::sharing::network::{Extension as _, SharedNetwork};
use hub_memory::sharing::operations::Sharing;
use hub_memory::sql::{text, write};
use hub_memory::store::Store;
use hub_memory::{Body, Call, Context, Error, Module as _, Request, Scope, Signals, Switches};
use hub_store::Secret;
use serde_json::{Value, json};

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

#[derive(Default)]
struct Toggle {
    sharing_off: AtomicBool,
    alone: AtomicBool,
}

impl Switches for Toggle {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Sharing || !self.sharing_off.load(Ordering::SeqCst)
    }
    fn collaboration(&self) -> bool {
        !self.alone.load(Ordering::SeqCst)
    }
}

const MEMBERS: &str = "SELECT hub_id||' '||leader_label||' '||(removed_at IS NOT NULL) AS text \
                       FROM interhub_members WHERE channel_id=$1 ORDER BY 1";
const MESSAGES: &str = "SELECT COALESCE(s.nickname,s.label)||': '||m.text||' ['||\
                        COALESCE(m.kind,'')||']' AS text FROM chat_messages m JOIN chat_threads t \
                        ON t.id=m.thread_id JOIN chat_sessions s ON s.id=m.author_id WHERE \
                        t.channel_id=$1 ORDER BY 1";
const EVENTS: &str = "SELECT id||' '||origin_hub_id||' '||(applied_at IS NOT NULL) AS text FROM \
                      interhub_events WHERE channel_id=$1 ORDER BY id";
const ESCALATIONS: &str = "SELECT id||' '||next_hub_id||' '||(answered_at IS NOT NULL) AS text \
                           FROM interhub_escalations WHERE channel_id=$1 ORDER BY 1";
const HINT: &str = "SELECT COALESCE(shared_project_hint,'-') AS text FROM interhub_channels \
                    WHERE channel_id=$1";
const ESCALATED: &str = "SELECT escalated_at AS text FROM interhub_escalations WHERE channel_id=$1";
const CHANNELS: &str = "SELECT c.name||' '||COALESCE(c.project_id,'-') AS text FROM \
                        chat_channels c WHERE c.id=$1";

const AUTHOR: &str = "SELECT author_id AS text FROM chat_messages WHERE id=$1";
const MENTIONED: &str = "SELECT recipient_id AS text FROM chat_deliveries WHERE message_id=$1 \
                         ORDER BY 1";
const PENDING_NOTICES: &str = "SELECT id AS text FROM chat_status_notices WHERE \
                               recipient_id=$1 AND cause='interhub_escalation'";
const GENERATION: &str = "SELECT CAST(code_generation AS INTEGER)||'' AS text FROM \
                          interhub_channels WHERE channel_id=$1";

/// [`said`] to the agent that `to` stands for here.
fn told(channel: &str, hub: &str, number: u8, words: &str, to: &str) -> Value {
    let mut statements = said(channel, hub, number, words, None, &now());
    statements.as_array_mut().unwrap().push(json!({
        "sql": "INSERT INTO chat_deliveries(message_id,recipient_id) VALUES($1,$2)",
        "values": [message(number), to] }));
    statements
}

/// The local channel of a hub, with its leader and one more session of it.
fn agents(hub: &str) -> Value {
    let channel = format!("local-{hub}");
    let session = |id: &str, nickname: &str| {
        json!({ "sql": "INSERT INTO chat_sessions(id,agent_id,key_hash,label,nickname,cli_kind,\
                        channel_id,event_at,lease_until,native_cwd) VALUES($1,$1,$1,$2,$2,'codex',\
                        $3,now(),'2099-01-01T00:00:00.000Z','$FOLDER')",
                "values": [id, nickname, channel] })
    };
    json!([
        { "sql": "INSERT INTO chat_channels(id,path,name,scope_key) VALUES($1,$1,$1,$1)",
          "values": [channel] },
        session(&format!("lead-{hub}"), &format!("lider-{hub}")),
        session(&format!("peer-{hub}"), &format!("par-{hub}")),
        { "sql": "UPDATE chat_channels SET leader_id=$2 WHERE id=$1",
          "values": [channel, format!("lead-{hub}")] },
    ])
}

/// The id of the message `number` of a test, and of its thread.
fn message(number: u8) -> String {
    format!("00000000-0000-4000-8000-0000000000{number:02}")
}

fn thread(number: u8) -> String {
    format!("11111111-0000-4000-8000-0000000000{number:02}")
}

/// What one of the leaders writes in a new thread of a channel.
fn said(channel: &str, hub: &str, number: u8, words: &str, kind: Option<&str>, at: &str) -> Value {
    let (id, thread) = (message(number), thread(number));
    json!([
        { "sql": "INSERT INTO chat_threads(id,channel_id,title,created_by,created_at) \
                  VALUES($1,$2,$3,$4,$5)",
          "values": [thread, channel, words, format!("lead-{hub}"), at] },
        { "sql": "INSERT INTO chat_messages(id,thread_id,author_id,text,request_id,request_hash,\
                  kind,created_at) VALUES($1,$2,$3,$4,$1,$1,$5,$6)",
          "values": [id, thread, format!("lead-{hub}"), words, kind, at] },
    ])
}

fn now() -> String {
    hub_js::iso_string(hub_memory::Clock::now_ms(&hub_memory::SystemClock)).unwrap()
}

fn minutes_ago(minutes: i64) -> String {
    let now = hub_memory::Clock::now_ms(&hub_memory::SystemClock);
    hub_js::iso_string(now - minutes * 60_000).unwrap()
}

struct Reference {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    port: u64,
    scratch: PathBuf,
    asked: u64,
    answers: HashMap<u64, Value>,
}

impl Reference {
    fn start() -> Self {
        let scratch = std::env::temp_dir().join(format!("hub-reference-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&scratch).unwrap();
        let mut node = Command::new("node");
        for variable in ["TMPDIR", "TEMP", "TMP"] {
            node.env(variable, &scratch);
        }
        let mut child = node
            .arg(fixtures().join("interhub-reference.mjs"))
            .env("REPOSITORY", repository())
            // 1.0.3 shortens the wait of a join only in a test process.
            .env("NODE_ENV", "test")
            .env("AGENTHUB_INTERHUB_JOIN_MS", "20000")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut started = Self {
            child,
            input,
            output,
            port: 0,
            scratch,
            asked: 0,
            answers: HashMap::new(),
        };
        started.port = started.line()["port"].as_u64().unwrap();
        started
    }

    fn line(&mut self) -> Value {
        let mut line = String::new();
        tokio::task::block_in_place(|| self.output.read_line(&mut line)).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// Sends a command without waiting for its answer.
    fn send(&mut self, mut request: Value) -> u64 {
        self.asked += 1;
        request["id"] = json!(self.asked);
        writeln!(self.input, "{request}").unwrap();
        self.asked
    }

    fn answer(&mut self, id: u64) -> Value {
        loop {
            if let Some(answer) = self.answers.remove(&id) {
                return answer;
            }
            let answer = self.line();
            self.answers.insert(answer["id"].as_u64().unwrap(), answer);
        }
    }

    fn ask(&mut self, request: Value) -> Value {
        let id = self.send(request.clone());
        let answer = self.answer(id);
        assert!(answer.get("refused").is_none(), "{request}: {answer}");
        answer["ok"].clone()
    }

    fn refused(&mut self, request: Value) -> Value {
        let id = self.send(request.clone());
        let answer = self.answer(id);
        assert!(answer.get("refused").is_some(), "{request}: {answer}");
        answer["refused"].clone()
    }

    fn texts(&mut self, query: &str, channel: &str) -> Vec<String> {
        let found = self.ask(json!({ "do": "sql", "query": query, "values": [channel] }));
        serde_json::from_value(found["texts"].clone()).unwrap()
    }
}

impl Drop for Reference {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

struct Ours {
    name: &'static str,
    directory: PathBuf,
    switches: Arc<Toggle>,
    context: Context,
    store: Store,
    module: Sharing,
    hub: Arc<Interhub>,
    network: SharedNetwork,
}

impl Ours {
    async fn start(name: &'static str, seed: u8, port: u64) -> Self {
        let directory = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("hub-interhub-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(directory.join("work")).unwrap();
        let switches = Arc::new(Toggle::default());
        let context = context(&directory, switches.clone(), Arc::new(Quiet));
        let seed = URL_SAFE_NO_PAD.encode([seed; 32]);
        let stored = Secret::new(JsValue::from(&json!({ "seed": seed, "name": name })));
        context.vault.save("sharing-identity", &stored).unwrap();
        let store = Store::new(context.clone());
        let chat = Chat::new(store.clone(), Timing::default(), Arc::new(|_: &str| true));
        let hub = Interhub::new(store.clone(), chat);
        let extension = hub.clone();
        let wake = Arc::new(Wake::default());
        let module = Sharing::connected(store.clone(), wake, Some(extension));
        let network = module.network().unwrap().clone();
        hub.attach(network.clone());
        let ours = Self {
            name,
            directory,
            switches,
            context,
            store,
            module,
            hub,
            network,
        };
        let folder = ours.directory.join("work").display().to_string();
        for statement in agents(name).as_array().unwrap() {
            let mut statement = statement.clone();
            let sql = statement["sql"]
                .as_str()
                .unwrap()
                .replace("$FOLDER", &folder);
            statement["sql"] = json!(sql);
            ours.run(&statement).await;
        }
        let settings = JsValue::from(&json!({
            "bootstrap": [format!("127.0.0.1:{port}")], "bind_host": "127.0.0.1",
        }));
        ours.network.configure(Some(&settings)).await.unwrap();
        ours
    }

    fn lead(&self) -> Caller {
        Caller {
            id: format!("lead-{}", self.name),
            channel_id: format!("local-{}", self.name),
            name: format!("lider-{}", self.name),
        }
    }

    async fn run(&self, statement: &Value) {
        let sql = statement["sql"].as_str().unwrap().to_owned();
        let values: Vec<Option<String>> = statement["values"]
            .as_array()
            .map(|values| {
                let text = |value: &Value| value.as_str().map(str::to_owned);
                values.iter().map(text).collect()
            })
            .unwrap_or_default();
        write(&self.context.db, move |transaction| {
            let values: Vec<_> = values.into_iter().map(Into::into).collect();
            transaction.query(&sql, &values)?;
            Ok::<_, Error>(())
        })
        .await
        .unwrap();
    }

    async fn say(&self, statements: Value) {
        for statement in statements.as_array().unwrap() {
            self.run(statement).await;
        }
        self.hub_changed().await;
    }

    /// What any change of the chat does: the outbox is published.
    async fn hub_changed(&self) {
        self.network.tick().await;
    }

    async fn texts(&self, query: &'static str, channel: &str) -> Vec<String> {
        let channel = channel.to_owned();
        write(&self.context.db, move |sql| {
            let rows = sql.query(query, &[channel.into()])?;
            Ok::<_, Error>(rows.iter().map(|row| text(row, "text")).collect())
        })
        .await
        .unwrap()
    }

    async fn share(&self) -> String {
        let project = uuid::Uuid::new_v4().to_string();
        self.share_as(&project).await;
        project
    }

    /// Creates the shared project `project` in this memory.
    async fn share_as(&self, project: &str) {
        self.run(&json!({ "sql": "INSERT INTO entities(id,kind,title,data) \
                                  VALUES($1,'project',$2,'{}')",
                          "values": [project, format!("Shared by {}", self.name)] }))
            .await;
        let vault = self.context.vault.clone();
        let id = project.to_owned();
        write(&self.context.db, move |sql| {
            let now = hub_memory::Clock::now_ms(&hub_memory::SystemClock);
            let book = hub_memory::sharing::projects::Book {
                sql,
                vault: &vault,
                now_ms: now,
            };
            book.create(&id).map(|_| ())
        })
        .await
        .unwrap();
    }

    async fn roster(&self, channel: &str) -> Value {
        self.hub
            .roster(channel, None)
            .await
            .unwrap()
            .unwrap()
            .to_serde()
    }

    async fn stop(self) {
        self.module.close().await.unwrap();
        // Windows does not remove the files of a memory that is still open.
        self.context.db.close();
        drop(self.store);
        let _ = fs::remove_dir_all(self.directory);
    }
}

/// Retries `done` while the hubs tick, or fails with `shown`.
macro_rules! until {
    ($what:expr, $tick:block, $done:expr, shown $shown:block) => {{
        let started = Instant::now();
        loop {
            if $done {
                break;
            }
            if started.elapsed() > Duration::from_secs(30) {
                $shown
                panic!("{}", $what);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            $tick
        }
        eprintln!("{}: {:?}", $what, started.elapsed());
    }};
    ($what:expr, $tick:block, $done:expr) => {
        until!($what, $tick, $done, shown {})
    };
}

/// Both hubs hold the same members, messages and log of a channel.
macro_rules! same {
    ($what:literal, $ours:ident, $theirs:ident, $channel:expr, $messages:expr) => {{
        until!(
            $what,
            {
                $ours.network.tick().await;
                $theirs.ask(json!({ "do": "tick" }));
            },
            $ours.texts(MESSAGES, $channel).await.len() == $messages
                && $ours.texts(MESSAGES, $channel).await == $theirs.texts(MESSAGES, $channel)
                && $ours.texts(EVENTS, $channel).await == $theirs.texts(EVENTS, $channel)
                && $ours.texts(MEMBERS, $channel).await == $theirs.texts(MEMBERS, $channel),
            shown {
                for query in [MESSAGES, EVENTS, MEMBERS] {
                    eprintln!("ours {:#?}", $ours.texts(query, $channel).await);
                    eprintln!("theirs {:#?}", $theirs.texts(query, $channel));
                }
                eprintln!("{:?}", $ours.hub.last_error());
                eprintln!("{}", $ours.network.status().await.unwrap().to_serde());
            }
        );
    }};
}

/// Who each hub of a roster brings, and how its own hub and the others are shown. A hub tells the
/// state of its agents and only the connection of the rest, so states compare by being local.
fn seen(roster: &Value) -> (Vec<String>, Vec<String>) {
    let (mut who, mut states) = (Vec::new(), Vec::new());
    for hub in roster["hubs"].as_array().unwrap() {
        for agent in hub["agents"].as_array().unwrap() {
            who.push(format!(
                "{} {} {}",
                hub["id"], agent["label"], agent["role"]
            ));
            states.push(format!("{} {}", hub["is_local"], agent["state"]));
        }
    }
    who.sort();
    states.sort();
    (who, states)
}

fn refusal(error: Error) -> Value {
    let error = hub_contracts::ContractError::from(error);
    json!([error.status, error.message])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn channels_work_with_a_1_0_3_hub_in_both_directions() {
    let mut theirs = Reference::start();
    theirs.ask(json!({ "do": "agents", "agents": agents("viejo") }));
    let ours = Ours::start("nuevo", 2, theirs.port).await;
    let lead = ours.lead();
    let their_lead = json!({ "id": "lead-viejo", "channel_id": "local-viejo",
                             "nickname": "lider-viejo", "label": "lider-viejo" });

    // The same refusals, in the same order.
    let short = theirs.refused(json!({ "do": "join", "caller": their_lead, "code": "short" }));
    let mine = ours.hub.join_channel(&lead, "short", None);
    let mine = tokio::time::timeout(Duration::from_secs(2), mine)
        .await
        .expect("a short code is refused at once")
        .unwrap_err();
    assert_eq!(refusal(mine), short);
    let member = json!({ "id": "peer-viejo", "channel_id": "local-viejo" });
    let denied = theirs.refused(json!({ "do": "join", "caller": member, "code": "short" }));
    let peer = Caller {
        id: "peer-nuevo".to_owned(),
        channel_id: "local-nuevo".to_owned(),
        name: "par-nuevo".to_owned(),
    };
    let mine = ours
        .hub
        .join_channel(&peer, "short", None)
        .await
        .unwrap_err();
    assert_eq!(refusal(mine), denied);

    // A channel of this hub, joined by 1.0.3.
    let created = ours
        .hub
        .create_channel(&lead, "Obra nueva", None, None)
        .await
        .unwrap()
        .to_serde();
    let (first, code) = (
        created["channel_id"].as_str().unwrap().to_owned(),
        created["code"].as_str().unwrap().to_owned(),
    );
    let own = ours.hub.join_channel(&lead, &code, None).await.unwrap_err();
    assert_eq!(refusal(own)[0], 409);
    let joined = theirs.ask(json!({ "do": "join", "caller": their_lead, "code": code }));
    assert_eq!(joined["channel_id"], json!(first), "{joined}");
    ours.say(said(
        &first,
        "nuevo",
        1,
        "hola desde el nuevo",
        None,
        &now(),
    ))
    .await;
    theirs.ask(json!({ "do": "write",
        "statements": said(&first, "viejo", 2, "hola desde 1.0.3", None, &now()) }));
    same!("a channel of ours", ours, theirs, &first, 2);
    until!(
        "both rosters",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        {
            let mine = seen(&ours.roster(&first).await);
            let their = seen(&theirs.ask(json!({ "do": "roster", "channel": first })));
            mine == their && mine.0.len() == 2 && mine.0.iter().all(|one| one.contains("leader"))
        },
        shown {
            eprintln!("ours {:#?}", seen(&ours.roster(&first).await));
            eprintln!("theirs {:#?}", seen(&theirs.ask(json!({ "do": "roster", "channel": first }))));
        }
    );

    // A mention of an agent of the other hub reaches that agent there.
    let theirs_here = ours.texts(AUTHOR, &message(2)).await.remove(0);
    let ours_there = theirs.texts(AUTHOR, &message(1)).remove(0);
    ours.say(told(&first, "nuevo", 15, "para vos", &theirs_here))
        .await;
    theirs.ask(json!({ "do": "write",
        "statements": told(&first, "viejo", 16, "y para vos", &ours_there) }));
    until!(
        "mentioned both ways",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        theirs.texts(MENTIONED, &message(15)) == ["lead-viejo"]
            && ours.texts(MENTIONED, &message(16)).await == ["lead-nuevo"]
    );

    // A new code is known to the members.
    ours.hub
        .rotate_code(&lead, &first, true, None)
        .await
        .unwrap();
    until!(
        "1.0.3 hears of the new code",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        theirs.texts(GENERATION, &first) == ["2"]
    );

    // A channel of 1.0.3, joined by this hub.
    let created = theirs.ask(json!({ "do": "create", "caller": their_lead, "name": "Obra vieja" }));
    let second = created["channel_id"].as_str().unwrap().to_owned();
    let their_code = created["code"].as_str().unwrap().to_owned();
    let joined = ours
        .hub
        .join_channel(&lead, &their_code, None)
        .await
        .unwrap()
        .to_serde();
    assert_eq!(joined["channel_id"], json!(second), "{joined}");
    ours.say(said(&second, "nuevo", 3, "entro yo", None, &now()))
        .await;
    theirs.ask(json!({ "do": "write",
        "statements": said(&second, "viejo", 4, "bienvenido", None, &now()) }));
    same!("a channel of 1.0.3", ours, theirs, &second, 2);
    theirs.ask(
        json!({ "do": "rotate", "caller": their_lead, "channel": second,
                       "action": "regenerate" }),
    );
    until!(
        "this hub hears of the new code",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        ours.texts(GENERATION, &second).await == ["2"]
    );

    // A question escalated each way, and resolved by the hub that was asked.
    let asked = minutes_ago(10);
    ours.say(said(
        &second,
        "nuevo",
        5,
        "¿quién sabe?",
        Some("question"),
        &asked,
    ))
    .await;
    same!("the question arrives", ours, theirs, &second, 3);
    let round = ours
        .hub
        .escalate(&lead, &second, &thread(5), &message(5))
        .await
        .unwrap()
        .to_serde();
    let escalation = round["escalation_id"].as_str().unwrap().to_owned();
    until!(
        "1.0.3 is asked",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        theirs.texts(ESCALATIONS, &second) == ours.texts(ESCALATIONS, &second).await
    );
    theirs.ask(
        json!({ "do": "resolve", "caller": their_lead, "channel": second,
                       "thread": thread(5), "escalation": escalation }),
    );
    until!(
        "resolved here",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        ours.texts(ESCALATIONS, &second).await[0].ends_with(" 1")
    );
    theirs.ask(json!({ "do": "write",
        "statements": said(&first, "viejo", 6, "¿y yo?", Some("question"), &asked) }));
    same!("their question arrives", ours, theirs, &first, 5);
    let unasked = ours.texts(PENDING_NOTICES, "lead-nuevo").await.len();
    let round = theirs.ask(
        json!({ "do": "escalate", "caller": their_lead, "channel": first,
                                   "thread": thread(6), "message": message(6) }),
    );
    let escalation = round["escalation_id"].as_str().unwrap().to_owned();
    until!(
        "this hub is asked",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        !ours.texts(ESCALATIONS, &first).await.is_empty()
            && ours.texts(PENDING_NOTICES, "lead-nuevo").await.len() == unasked + 1
    );
    ours.hub
        .resolve_escalation(&lead, &first, &thread(6), &escalation)
        .await
        .unwrap();
    until!(
        "resolved in 1.0.3",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        theirs.texts(ESCALATIONS, &first)[0].ends_with(" 1")
    );

    // A hub the creator no longer lists is told nothing, and what it writes is not taken.
    let expel = "UPDATE interhub_members SET removed_at=now() WHERE channel_id=$1 AND hub_id<>$2";
    let their_id = hub_of(&ours.texts(MEMBERS, &first).await, "lider-viejo");
    let my_id = hub_of(&ours.texts(MEMBERS, &first).await, "lider-nuevo");
    ours.run(&json!({ "sql": expel, "values": [first, my_id] }))
        .await;
    let before = ours.texts(MESSAGES, &first).await;
    let their_before = theirs.texts(MESSAGES, &first);
    ours.say(said(&first, "nuevo", 7, "ya no te cuento", None, &now()))
        .await;
    theirs.ask(json!({ "do": "write",
        "statements": said(&first, "viejo", 8, "¿me oyen?", None, &now()) }));
    for _ in 0..15 {
        ours.network.tick().await;
        theirs.ask(json!({ "do": "tick" }));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(ours.texts(MESSAGES, &first).await.len(), before.len() + 1);
    assert_eq!(theirs.texts(MESSAGES, &first).len(), their_before.len() + 1);

    // And the other way around.
    theirs.ask(json!({ "do": "write",
        "statements": [{ "sql": expel, "values": [second, their_id] }] }));
    let before = ours.texts(MESSAGES, &second).await;
    let their_before = theirs.texts(MESSAGES, &second);
    ours.say(said(&second, "nuevo", 9, "¿sigo?", None, &now()))
        .await;
    theirs.ask(json!({ "do": "write",
        "statements": said(&second, "viejo", 10, "no sigues", None, &now()) }));
    for _ in 0..15 {
        ours.network.tick().await;
        theirs.ask(json!({ "do": "tick" }));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(ours.texts(MESSAGES, &second).await.len(), before.len() + 1);
    assert_eq!(
        theirs.texts(MESSAGES, &second).len(),
        their_before.len() + 1
    );

    // A code that was replaced or revoked admits nobody, on either side.
    let created = ours
        .hub
        .create_channel(&lead, "Con código viejo", None, None)
        .await
        .unwrap()
        .to_serde();
    let third = created["channel_id"].as_str().unwrap().to_owned();
    let old = created["code"].as_str().unwrap().to_owned();
    ours.hub
        .rotate_code(&lead, &third, true, None)
        .await
        .unwrap();
    let waiting = theirs.send(json!({ "do": "join", "caller": their_lead, "code": old }));
    let created = theirs.ask(json!({ "do": "create", "caller": their_lead, "name": "Revocado" }));
    let fourth = created["channel_id"].as_str().unwrap().to_owned();
    let revoked = created["code"].as_str().unwrap().to_owned();
    theirs.ask(
        json!({ "do": "rotate", "caller": their_lead, "channel": fourth,
                       "action": "revoke" }),
    );
    let join = ours.hub.join_channel(&lead, &revoked, None);
    let ticking = async {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        }
    };
    tokio::select! {
        answer = join => panic!("a revoked code answered: {:?}", answer.map(|a| a.to_serde())),
        () = ticking => {}
        () = tokio::time::sleep(Duration::from_secs(12)) => {}
    }
    assert_eq!(ours.texts(MEMBERS, &third).await.len(), 1);
    assert!(ours.texts(CHANNELS, &fourth).await.is_empty());
    // 1.0.3 gives up after its own deadline, with the answer of an unknown code.
    let gave_up = theirs.answer(waiting);
    assert_eq!(gave_up["refused"][0], 404, "{gave_up}");

    ours.stop().await;
}

fn hub_of(members: &[String], label: &str) -> String {
    let found = members
        .iter()
        .find(|member| member.contains(label))
        .unwrap();
    found.split(' ').next().unwrap().to_owned()
}

/// The project of a channel travels with the join, whichever side created it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_project_of_a_channel_reaches_who_joins_it_in_both_directions() {
    let mut theirs = Reference::start();
    theirs.ask(json!({ "do": "agents", "agents": agents("viejo") }));
    let ours = Ours::start("nuevo", 2, theirs.port).await;
    let lead = ours.lead();
    let their_lead = json!({ "id": "lead-viejo", "channel_id": "local-viejo",
                             "nickname": "lider-viejo", "label": "lider-viejo" });

    let project = ours.share().await;
    let created = ours
        .hub
        .create_channel(&lead, "Con proyecto nuevo", Some(&project), None)
        .await
        .unwrap()
        .to_serde();
    let first = created["channel_id"].as_str().unwrap().to_owned();
    assert_eq!(created["project_id"], json!(project), "{created}");
    let joined = theirs.ask(json!({ "do": "join", "caller": their_lead, "code": created["code"] }));
    assert_eq!(joined["project_id"], json!(project), "{joined}");
    assert!(joined.get("project_notice").is_none(), "{joined}");

    let shared = theirs.ask(json!({ "do": "share" }));
    let their_project = shared["project"].as_str().unwrap().to_owned();
    let created = theirs.ask(json!({ "do": "create", "caller": their_lead,
                                     "name": "Con proyecto viejo", "project": their_project }));
    let second = created["channel_id"].as_str().unwrap().to_owned();
    assert_eq!(created["project_id"], json!(their_project), "{created}");
    let code = created["code"].as_str().unwrap();
    let joined = ours
        .hub
        .join_channel(&lead, code, None)
        .await
        .unwrap()
        .to_serde();
    assert_eq!(joined["project_id"], json!(their_project), "{joined}");
    assert!(joined.get("project_notice").is_none(), "{joined}");
    until!(
        "both hold both projects",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        ours.texts(CHANNELS, &first).await == theirs.texts(CHANNELS, &first)
            && ours.texts(CHANNELS, &second).await == theirs.texts(CHANNELS, &second)
            && ours.texts(EVENTS, &first).await == theirs.texts(EVENTS, &first)
            && ours.texts(EVENTS, &second).await == theirs.texts(EVENTS, &second)
    );
    assert!(ours.hub.list_orphans().await.unwrap().is_empty());

    // A project chosen after the join is declared by the next pass.
    let created = ours
        .hub
        .create_channel(&lead, "Proyecto después", None, None)
        .await
        .unwrap()
        .to_serde();
    let third = created["channel_id"].as_str().unwrap().to_owned();
    theirs.ask(json!({ "do": "join", "caller": their_lead, "code": created["code"] }));
    let later = ours.share().await;
    ours.hub
        .assign_project(&lead, &third, &later)
        .await
        .unwrap();
    ours.hub.reconcile_projects().await.unwrap();
    until!(
        "1.0.3 is told the project",
        {
            ours.network.tick().await;
            theirs.ask(json!({ "do": "tick" }));
        },
        theirs.texts(HINT, &third) == [later.clone()]
    );

    ours.stop().await;
}

/// A project that each side created on its own under one id is not replaced, and both versions say
/// the same about it. Each direction has its own pair: once they sync, the two copies close the
/// connection between their hubs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflicting_project_is_reported_alike_in_both_directions() {
    let their_lead = json!({ "id": "lead-viejo", "channel_id": "local-viejo",
                             "nickname": "lider-viejo", "label": "lider-viejo" });

    let mut theirs = Reference::start();
    theirs.ask(json!({ "do": "agents", "agents": agents("viejo") }));
    let ours = Ours::start("nuevo", 2, theirs.port).await;
    let mine = ours.share().await;
    theirs.ask(json!({ "do": "share", "under": mine }));
    let created = ours
        .hub
        .create_channel(&ours.lead(), "Choque allá", Some(&mine), None)
        .await
        .unwrap()
        .to_serde();
    let refused_there =
        theirs.ask(json!({ "do": "join", "caller": their_lead, "code": created["code"] }));
    ours.stop().await;

    let mut theirs = Reference::start();
    theirs.ask(json!({ "do": "agents", "agents": agents("viejo") }));
    let ours = Ours::start("nuevo", 2, theirs.port).await;
    let shared = theirs.ask(json!({ "do": "share" }))["project"]
        .as_str()
        .unwrap()
        .to_owned();
    ours.share_as(&shared).await;
    let created = theirs.ask(json!({ "do": "create", "caller": their_lead,
                                     "name": "Choque acá", "project": shared }));
    let refused_here = ours
        .hub
        .join_channel(&ours.lead(), created["code"].as_str().unwrap(), None)
        .await
        .unwrap()
        .to_serde();
    ours.stop().await;

    assert!(
        refused_there["project_notice"].is_string(),
        "{refused_there}"
    );
    assert_eq!(
        refused_here["project_notice"],
        refused_there["project_notice"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_hubs_of_this_version_share_a_channel_and_its_project() {
    // Only its DHT is used here.
    let dht = Reference::start();
    let creator = Ours::start("creador", 2, dht.port).await;
    let joiner = Ours::start("invitado", 3, dht.port).await;
    let lead = creator.lead();

    let project = creator.share().await;
    let created = creator
        .hub
        .create_channel(&lead, "Dos nuevos", Some(&project), None)
        .await
        .unwrap()
        .to_serde();
    let channel = created["channel_id"].as_str().unwrap().to_owned();
    let joined = joiner
        .hub
        .join_channel(&joiner.lead(), created["code"].as_str().unwrap(), None)
        .await
        .unwrap()
        .to_serde();
    assert_eq!(joined["project_id"], json!(project), "{joined}");
    creator
        .say(said(&channel, "creador", 11, "bienvenido", None, &now()))
        .await;
    joiner
        .say(said(&channel, "invitado", 12, "gracias", None, &now()))
        .await;
    until!(
        "two of ours",
        {
            creator.network.tick().await;
            joiner.network.tick().await;
        },
        creator.texts(MESSAGES, &channel).await.len() == 2
            && creator.texts(MESSAGES, &channel).await
                == joiner.texts(MESSAGES, &channel).await
            && creator.texts(EVENTS, &channel).await == joiner.texts(EVENTS, &channel).await
            && creator.texts(MEMBERS, &channel).await == joiner.texts(MEMBERS, &channel).await,
        shown {
            for hub in [&creator, &joiner] {
                for query in [MESSAGES, EVENTS, MEMBERS] {
                    eprintln!("{} {:#?}", hub.name, hub.texts(query, &channel).await);
                }
                eprintln!("{:?}", hub.hub.last_error());
                eprintln!("{}", hub.network.status().await.unwrap().to_serde());
            }
        }
    );
    let roster = creator.roster(&channel).await;
    assert_eq!(roster["hub_count"], 2, "{roster}");

    // Only the leader of the creator manages the code; a member adds agents of its own project.
    let denied = joiner
        .hub
        .rotate_code(&joiner.lead(), &channel, true, None)
        .await
        .unwrap_err();
    assert_eq!(refusal(denied)[0], 403);
    let added = joiner
        .hub
        .local_agent(&joiner.lead(), &channel, "peer-invitado", true)
        .await;
    assert_eq!(refusal(added.unwrap_err())[0], 403);

    // Restored copy: the log lost here is read again from the other hub.
    joiner
        .run(
            &json!({ "sql": "DELETE FROM interhub_events WHERE channel_id=$1",
                      "values": [channel] }),
        )
        .await;
    joiner.hub.restore().await.unwrap();
    until!(
        "read again",
        {
            creator.network.tick().await;
            joiner.network.tick().await;
        },
        creator.texts(EVENTS, &channel).await.len() == joiner.texts(EVENTS, &channel).await.len()
    );

    // Off and on again, with a message said meanwhile.
    joiner.module.pause().await.unwrap();
    creator
        .say(said(
            &channel,
            "creador",
            13,
            "mientras no estabas",
            None,
            &now(),
        ))
        .await;
    assert_eq!(joiner.texts(MESSAGES, &channel).await.len(), 2);
    joiner.module.resume().await.unwrap();
    until!(
        "after the pause",
        {
            creator.network.tick().await;
            joiner.network.tick().await;
        },
        joiner.texts(MESSAGES, &channel).await.len() == 3
    );

    // Sharing off: nothing travels and no round is swept, while the memory goes on working.
    joiner.switches.sharing_off.store(true, Ordering::SeqCst);
    joiner
        .module
        .modules_changed(ModuleId::Sharing)
        .await
        .unwrap();
    assert_eq!(joiner.network.peers().len(), 0);
    assert_eq!(joiner.hub.sweep_escalations().await.unwrap(), (0, 0));
    creator
        .say(said(
            &channel,
            "creador",
            14,
            "mientras está apagado",
            None,
            &now(),
        ))
        .await;
    joiner.network.tick().await;
    assert_eq!(joiner.texts(MESSAGES, &channel).await.len(), 3);
    let note = json!({ "provider": "manual", "account": "me", "external_id": "n",
                       "kind": "document", "title": "Written while off",
                       "fragments": [{ "text": "body" }] });
    joiner
        .store
        .ingest(Some(&note), "user", false)
        .await
        .unwrap();
    joiner.switches.sharing_off.store(false, Ordering::SeqCst);
    joiner
        .module
        .modules_changed(ModuleId::Sharing)
        .await
        .unwrap();
    until!(
        "switched on again",
        {
            creator.network.tick().await;
            joiner.network.tick().await;
        },
        joiner.texts(MESSAGES, &channel).await.len() == 4
    );

    // A third member is made known to the one already there.
    let third = Ours::start("tercero", 4, dht.port).await;
    third
        .hub
        .join_channel(&third.lead(), created["code"].as_str().unwrap(), None)
        .await
        .unwrap();
    until!(
        "three hubs",
        {
            creator.network.tick().await;
            joiner.network.tick().await;
            third.network.tick().await;
        },
        joiner.texts(MEMBERS, &channel).await.len() == 3
            && joiner.texts(MEMBERS, &channel).await == third.texts(MEMBERS, &channel).await
            && third.texts(MESSAGES, &channel).await.len() == 4
    );

    // With sharing off a due round stays as it is.
    let asked = minutes_ago(10);
    let question = said(
        &channel,
        "invitado",
        17,
        "¿quién sabe?",
        Some("question"),
        &asked,
    );
    joiner.say(question).await;
    joiner
        .hub
        .escalate(&joiner.lead(), &channel, &thread(17), &message(17))
        .await
        .unwrap();
    let due = "2000-01-01T00:00:00.000Z";
    joiner
        .run(
            &json!({ "sql": "UPDATE interhub_escalations SET escalated_at=$2 WHERE channel_id=$1",
                      "values": [channel, due] }),
        )
        .await;
    joiner.switches.sharing_off.store(true, Ordering::SeqCst);
    joiner
        .module
        .modules_changed(ModuleId::Sharing)
        .await
        .unwrap();
    assert_eq!(joiner.hub.sweep_escalations().await.unwrap(), (0, 0));
    assert_eq!(joiner.texts(ESCALATED, &channel).await, [due]);
    joiner.switches.sharing_off.store(false, Ordering::SeqCst);
    joiner
        .module
        .modules_changed(ModuleId::Sharing)
        .await
        .unwrap();

    // A member whose own copy names it the creator changes the code of nobody else.
    let id = hub_of(&joiner.texts(MEMBERS, &channel).await, "lider-invitado");
    joiner
        .run(
            &json!({ "sql": "UPDATE interhub_channels SET creator_hub_id=$2 WHERE channel_id=$1",
                      "values": [channel, id] }),
        )
        .await;
    let creators = creator.texts(GENERATION, &channel).await;
    let thirds = third.texts(GENERATION, &channel).await;
    let joiners = joiner.texts(GENERATION, &channel).await;
    joiner
        .hub
        .rotate_code(&joiner.lead(), &channel, true, None)
        .await
        .unwrap();
    for _ in 0..15 {
        joiner.network.tick().await;
        creator.network.tick().await;
        third.network.tick().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_ne!(joiner.texts(GENERATION, &channel).await, joiners);
    assert_eq!(creator.texts(GENERATION, &channel).await, creators);
    assert_eq!(third.texts(GENERATION, &channel).await, thirds);
    third.stop().await;

    joiner.stop().await;
    creator.stop().await;
}

/// An answer with what each run makes up replaced.
fn alike(value: &Value) -> Value {
    match value {
        Value::String(text) if uuid::Uuid::parse_str(text).is_ok() => json!("<id>"),
        Value::String(text) if text.ends_with('Z') && hub_js::parse_date(text).is_some() => {
            json!("<time>")
        }
        Value::Array(items) => items.iter().map(alike).collect(),
        Value::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, value)| match key.as_str() {
                    "code" if value.is_string() => (key.clone(), json!("<code>")),
                    _ => (key.clone(), alike(value)),
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The same call to both versions, which have to answer alike.
struct Pair {
    ours: Ours,
    theirs: Reference,
}

impl Pair {
    /// Both answers: `{"ok": ..}` or `{"refused": [status, message]}`.
    async fn tool(&mut self, agent: Option<&str>, operation: &str, input: Value) -> [Value; 2] {
        let folder = self.ours.directory.join("work").display().to_string();
        let context = agent.map(|id| {
            let mut context = AgentContext::native(id, "codex", id, &folder);
            context.session_id = id.to_owned();
            context
        });
        let call = Call {
            operation: format!("chat_interhub_{operation}"),
            raw: Some(JsValue::from(&input)),
            input: Value::Null,
            caller: Asking {
                actor: "mcp".into(),
                agent: context,
            },
            scope: Scope::default(),
            cancel: Cancel::never(),
        };
        let mine = match self.ours.hub.call(call).await {
            Ok(answer) => json!({ "ok": answer.to_serde() }),
            Err(error) => json!({ "refused": [error.status, error.message] }),
        };
        let agent =
            agent.map(|id| json!({ "agent_id": id, "session_id": id, "cli_kind": "codex" }));
        let id = self.theirs.send(
            json!({ "do": "tool", "operation": format!("chat_interhub_{operation}"),
                                          "input": input, "agent": agent }),
        );
        let mut their = self.theirs.answer(id);
        their.as_object_mut().unwrap().remove("id");
        [mine, their]
    }

    /// Asks both the same and compares what they answer.
    async fn same(&mut self, agent: Option<&str>, operation: &str, input: Value) -> [Value; 2] {
        let [mine, their] = self.tool(agent, operation, input.clone()).await;
        assert_eq!(alike(&mine), alike(&their), "{operation} {input}");
        eprintln!(
            "{operation}: {}",
            mine.get("refused").unwrap_or(&json!("ok"))
        );
        [mine, their]
    }

    /// [`Pair::same`] where each side is asked about its own channel.
    async fn on(
        &mut self,
        agent: Option<&str>,
        operation: &str,
        channel: &[String; 2],
        extra: Value,
    ) -> Value {
        let (mut mine, mut their) = (extra.clone(), extra);
        mine["channel_id"] = json!(channel[0]);
        their["channel_id"] = json!(channel[1]);
        let [mine, _] = self.tool(agent, operation, mine).await;
        let [_, their] = self.tool(agent, operation, their).await;
        assert_eq!(alike(&mine), alike(&their), "{operation}");
        eprintln!(
            "{operation}: {}",
            mine.get("refused").unwrap_or(&json!("ok"))
        );
        mine
    }

    /// A route of the console, where each side names its own channel and project.
    async fn route(&mut self, path: &str, query: [Value; 2], id: [&str; 2]) {
        let route = self
            .ours
            .hub
            .routes()
            .iter()
            .find(|route| route.path == path);
        let request = Request {
            params: vec![("id".to_owned(), id[0].to_owned())],
            query: JsValue::from(&query[0]),
            headers: Vec::new(),
            body: None,
            actor: Some("person".to_owned()),
            cancel: Cancel::never(),
        };
        let mine = match self.ours.hub.handle(route.unwrap(), request).await {
            Ok(response) => {
                assert_eq!(response.headers, [("Cache-Control", "no-store".to_owned())]);
                match response.body {
                    // A refusal of these routes is a response, which keeps its header.
                    Body::Json(body) if response.status >= 400 => {
                        let detail = body.to_serde()["detail"].clone();
                        json!({ "refused": [response.status, detail] })
                    }
                    Body::Json(body) => json!({ "ok": body.to_serde() }),
                    other => panic!("{other:?}"),
                }
            }
            Err(error) => json!({ "refused": [error.status, error.message] }),
        };
        let asked = self
            .theirs
            .send(json!({ "do": "route", "path": path, "query": query[1],
                                             "params": { "id": id[1] } }));
        let mut their = self.theirs.answer(asked);
        their.as_object_mut().unwrap().remove("id");
        assert_eq!(alike(&mine), alike(&their), "{path} {query:?}");
        eprintln!("{path}: {}", mine.get("refused").unwrap_or(&json!("ok")));
    }
}

fn answered(answers: &[Value; 2], field: &str) -> [String; 2] {
    let of = |answer: &Value| answer["ok"][field].as_str().unwrap().to_owned();
    [of(&answers[0]), of(&answers[1])]
}

/// Each hub works on its own, under one identity and one set of agents, so that their answers
/// differ only in what each run makes up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_tools_and_routes_answer_as_1_0_3() {
    let mut theirs = Reference::start();
    theirs.ask(json!({ "do": "agents", "agents": agents("owner") }));
    let ours = Ours::start("owner", 1, theirs.port).await;
    let mut pair = Pair { ours, theirs };
    let (lead, peer) = (Some("lead-owner"), Some("peer-owner"));
    let missing = "99999999-0000-4000-8000-000000000000";

    pair.same(None, "create", json!({ "name": "x" })).await;
    pair.same(None, "create", json!({})).await;
    pair.same(lead, "create", json!({})).await;
    pair.same(
        lead,
        "create",
        json!({ "name": "  ", "role": "boss", "extra": 1 }),
    )
    .await;
    pair.same(lead, "code", json!({ "channel_id": "x", "action": "drop" }))
        .await;
    let revoke = json!({ "channel_id": missing, "action": "revoke", "role": "owner" });
    pair.same(lead, "code", revoke).await;
    pair.same(Some("ghost-agent"), "create", json!({ "name": "x" }))
        .await;
    pair.same(
        lead,
        "create",
        json!({ "name": "x", "project_id": missing }),
    )
    .await;
    pair.same(lead, "join", json!({ "code": "short" })).await;

    let created = pair.same(lead, "create", json!({ "name": "Canal" })).await;
    let channel = answered(&created, "channel_id");

    let (stranger, leader) = (
        pair.on(peer, "hubs", &channel, json!({})).await,
        pair.on(lead, "hubs", &channel, json!({})).await,
    );
    assert_eq!(stranger["refused"][0], 403);
    assert_eq!(leader["ok"]["hubs"].as_array().unwrap().len(), 1);
    let member = json!({ "session_id": "peer-owner" });
    pair.on(lead, "add_local_agent", &channel, member.clone())
        .await;
    pair.on(peer, "hubs", &channel, json!({})).await;
    pair.on(peer, "code", &channel, json!({ "action": "revoke" }))
        .await;
    pair.on(lead, "remove_local_agent", &channel, member).await;
    pair.on(peer, "hubs", &channel, json!({})).await;

    // Without a project: the console lists it, with no candidate and then with one.
    let page = |query: Value| [query.clone(), query];
    let orphans = "/api/memory/interhub/orphans";
    let roster = "/api/memory/interhub/channels/:id/roster";
    pair.route(orphans, page(json!({})), ["", ""]).await;
    pair.on(
        lead,
        "assign_project",
        &channel,
        json!({ "project_id": missing }),
    )
    .await;
    let project = uuid::Uuid::new_v4().to_string();
    pair.ours.share_as(&project).await;
    let shared = pair
        .theirs
        .ask(json!({ "do": "share", "title": "Shared by owner" }));
    let project = [project, shared["project"].as_str().unwrap().to_owned()];
    pair.on(lead, "hubs", &channel, json!({})).await;
    for query in [
        json!({}),
        json!({ "limit": "1", "offset": "1" }),
        json!({ "limit": "0" }),
        json!({ "other": "1" }),
    ] {
        pair.route(orphans, page(query), ["", ""]).await;
    }
    let [a, _] = pair
        .tool(
            lead,
            "assign_project",
            json!({ "channel_id": channel[0], "project_id": project[0] }),
        )
        .await;
    let [_, b] = pair
        .tool(
            lead,
            "assign_project",
            json!({ "channel_id": channel[1], "project_id": project[1] }),
        )
        .await;
    assert!(a.get("ok").is_some(), "{a}");
    assert_eq!(alike(&a), alike(&b));

    // An agent of the project of the leader is added, reads the channel and is taken out.
    let placed = |project: &str| {
        json!({ "sql": "UPDATE chat_channels SET project_id=$1 WHERE id='local-owner'",
                "values": [project] })
    };
    pair.ours.run(&placed(&project[0])).await;
    pair.theirs
        .ask(json!({ "do": "write", "statements": [placed(&project[1])] }));
    let member = json!({ "session_id": "peer-owner" });
    let added = pair
        .on(lead, "add_local_agent", &channel, member.clone())
        .await;
    assert!(added.get("ok").is_some(), "{added}");
    let inside = pair.on(peer, "hubs", &channel, json!({})).await;
    assert!(inside.get("ok").is_some(), "{inside}");
    let removed = pair.on(lead, "remove_local_agent", &channel, member).await;
    assert!(removed.get("ok").is_some(), "{removed}");
    pair.on(peer, "hubs", &channel, json!({})).await;

    let ids = [channel[0].as_str(), channel[1].as_str()];
    pair.route(roster, page(json!({})), ids).await;
    pair.route(roster, page(json!({ "project_id": missing })), ids)
        .await;
    let scoped = [
        json!({ "project_id": project[0] }),
        json!({ "project_id": project[1] }),
    ];
    pair.route(roster, scoped.clone(), ids).await;
    pair.route(roster, scoped, ["x", "x"]).await;

    pair.on(
        lead,
        "code",
        &channel,
        json!({ "action": "regenerate", "role": "reader" }),
    )
    .await;
    pair.on(lead, "code", &channel, json!({ "action": "revoke" }))
        .await;
    let nothing = json!({ "thread_id": missing, "question_message_id": missing });
    pair.on(lead, "escalate", &channel, nothing).await;
    let nothing = json!({ "thread_id": missing, "escalation_id": missing });
    pair.on(lead, "resolve_escalation", &channel, nothing).await;
    let other = json!({ "session_key": "0".repeat(32) });
    pair.on(lead, "hubs", &channel, other).await;

    let closed = "UPDATE chat_sessions SET closed_at=now() WHERE id='peer-owner'";
    pair.ours.run(&json!({ "sql": closed })).await;
    pair.theirs
        .ask(json!({ "do": "write", "statements": [{ "sql": closed }] }));
    let refused = pair.on(peer, "hubs", &channel, json!({})).await;
    assert_eq!(refused["refused"][0], 403);

    // The console reads nothing while collaboration is off.
    pair.ours.switches.alone.store(true, Ordering::SeqCst);
    let route = pair
        .ours
        .hub
        .routes()
        .iter()
        .find(|route| route.path == orphans);
    let request = Request {
        params: Vec::new(),
        query: JsValue::from(&json!({})),
        headers: Vec::new(),
        body: None,
        actor: Some("person".to_owned()),
        cancel: Cancel::never(),
    };
    let error = pair.ours.hub.handle(route.unwrap(), request).await;
    let error = error.map(|_| ()).unwrap_err();
    assert_eq!(
        json!([error.status, error.message]),
        json!([403, "La colaboración está desactivada en Ajustes"])
    );
    pair.ours.stop().await;
}
