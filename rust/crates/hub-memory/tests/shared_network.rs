//! The network of the shared projects against 1.0.3, both on a DHT of this machine only.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{context, fixtures, repository};
use hub_contracts::modules::ModuleId;
use hub_js::JsValue;
use hub_memory::jobs::Wake;
use hub_memory::sharing::events::Message;
use hub_memory::sharing::network::{Extension, ExtensionTopic, Peer, SharedNetwork};
use hub_memory::sharing::operations::Sharing;
use hub_memory::sharing::projects::Book;
use hub_memory::sql::{text, write};
use hub_memory::store::Store;
use hub_memory::{
    Body, Call, Caller, Cancel, Clock as _, Context, Error, Module as _, Reply, Request, Scope,
    Signals, Switches, SystemClock,
};
use hub_net::ReceivedFrame;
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
}

impl Switches for Toggle {
    fn enabled(&self, module: ModuleId) -> bool {
        module != ModuleId::Sharing || !self.sharing_off.load(Ordering::SeqCst)
    }
    fn collaboration(&self) -> bool {
        true
    }
}

struct Reference {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    port: u64,
    scratch: PathBuf,
}

impl Reference {
    /// As `common::reference`, for a program that stays alive: its folder goes with it.
    fn start() -> Self {
        let scratch = std::env::temp_dir().join(format!("hub-reference-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&scratch).unwrap();
        let mut node = Command::new("node");
        for variable in ["TMPDIR", "TEMP", "TMP"] {
            node.env(variable, &scratch);
        }
        let mut child = node
            .arg(fixtures().join("network-reference.mjs"))
            .env("REPOSITORY", repository())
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
        };
        started.port = started.line()["port"].as_u64().unwrap();
        started
    }

    fn line(&mut self) -> Value {
        let mut line = String::new();
        tokio::task::block_in_place(|| self.output.read_line(&mut line)).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn ask(&mut self, request: Value) -> Value {
        writeln!(self.input, "{request}").unwrap();
        let answer = self.line();
        assert!(answer.get("error").is_none(), "{request}: {answer}");
        answer["ok"].clone()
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
    context: Context,
    store: Store,
    network: SharedNetwork,
}

impl Ours {
    async fn book<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Book<'_, '_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let (vault, now) = (self.context.vault.clone(), SystemClock.now_ms());
        write(&self.context.db, move |sql| {
            work(&Book {
                sql,
                vault: &vault,
                now_ms: now,
            })
        })
        .await
    }

    async fn texts(&self, query: &'static str) -> Vec<String> {
        write(&self.context.db, move |sql| {
            let rows = sql.query(query, &[])?;
            Ok(rows.iter().map(|row| text(row, "text")).collect())
        })
        .await
        .unwrap()
    }

    async fn messages(&self) -> Vec<String> {
        self.texts(
            "SELECT payload->>'text' AS text FROM shared_events WHERE payload->>'kind'='message' \
             ORDER BY text",
        )
        .await
    }

    async fn sources(&self) -> Vec<String> {
        self.texts(
            "SELECT e.title AS text FROM sources s JOIN entities e ON e.id=s.entity_id ORDER BY 1",
        )
        .await
    }

    async fn pause_tool(&self, module: &Sharing, project: &str, paused: bool) {
        let input = json!({ "project_id": project, "paused": paused });
        let call = Call {
            operation: "shared_pause".to_owned(),
            raw: Some(JsValue::from(&input)),
            input,
            caller: Caller {
                actor: "user".to_owned(),
                agent: None,
            },
            scope: Scope::default(),
            cancel: Cancel::never(),
        };
        let answer = module.call(call).await.unwrap().to_serde();
        assert_eq!(answer, json!({ "paused": paused }));
    }

    async fn status(&self) -> Value {
        self.network.status().await.unwrap().to_serde()
    }

    async fn say(&self, project: &str, words: &'static str) {
        let project = project.to_owned();
        let expires = hub_js::iso_string(SystemClock.now_ms() + 3_600_000).unwrap();
        self.book(move |book| {
            let message = Message {
                text: words,
                expires_at: &expires,
                to_member: None,
                to_agent: None,
                reply_to: None,
            };
            book.message(&project, message, None).map(|_| ())
        })
        .await
        .unwrap();
    }
}

/// Ticks both hubs until `done`, or fails with what each one shows.
macro_rules! until {
    ($what:literal, $ours:ident, $theirs:ident, $done:expr) => {{
        let started = Instant::now();
        loop {
            if $done {
                break;
            }
            if started.elapsed() > Duration::from_secs(90) {
                let theirs = $theirs.ask(json!({ "do": "state" }));
                panic!("{}: {}\n{theirs}", $what, $ours.status().await);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            $ours.network.tick().await;
            $theirs.ask(json!({ "do": "tick" }));
        }
        eprintln!("{}: {:?}", $what, started.elapsed());
    }};
}

/// What a route of the update hints answers to the desktop.
async fn hint_route(module: &Sharing, method: &str, path: &str, body: Option<Value>) -> Value {
    let mut routes = module.routes().iter();
    let route = routes
        .find(|route| route.path == path && route.method == method)
        .unwrap();
    let request = Request {
        params: Vec::new(),
        query: JsValue::from(&json!({})),
        headers: Vec::new(),
        body: body.as_ref().map(JsValue::from),
        actor: Some("user".to_owned()),
        cancel: Cancel::never(),
    };
    match module.handle(route, request).await.unwrap().body {
        Body::Json(body) => body.to_serde(),
        _ => Value::Null,
    }
}

/// How many hints this hub accepted; no answer body stands for none.
async fn generation(module: &Sharing) -> f64 {
    let answer = hint_route(module, "GET", "/api/internal/update-hint", None).await;
    answer["generation"].as_f64().unwrap_or_default()
}

fn synced(status: &Value) -> bool {
    let peers = status["peers"].as_array().unwrap();
    !peers.is_empty()
        && peers
            .iter()
            .all(|peer| peer["state"] == "synced" && peer["total"] == peer["confirmed"])
}

fn strings(value: &Value) -> Vec<String> {
    let items = value.as_array().unwrap().iter();
    items
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_project_is_replicated_with_a_1_0_3_hub_in_both_directions() {
    let mut theirs = Reference::start();
    let directory = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("hub-network-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&directory).unwrap();
    let switches = Arc::new(Toggle::default());
    let context = context(&directory, switches.clone(), Arc::new(Quiet));
    let seed = URL_SAFE_NO_PAD.encode([2_u8; 32]);
    let stored = Secret::new(JsValue::from(
        &json!({ "seed": seed, "name": "maintainer" }),
    ));
    context.vault.save("sharing-identity", &stored).unwrap();
    let store = Store::new(context.clone());
    let module = Sharing::connected(store.clone(), Arc::new(Wake::default()), None);
    let network = module.network().unwrap().clone();
    let ours = Ours {
        context,
        store,
        network,
    };

    let who = ours.book(|book| book.identity()).await.unwrap();
    let public = who.public();
    let member = json!({ "id": public.id, "signing": public.signing,
                         "encryption": public.encryption, "name": public.name });
    let shared = theirs.ask(json!({ "do": "share", "member": member }));
    let project = shared["project"].as_str().unwrap().to_owned();
    let invitation = JsValue::from(&shared["invitation"]);
    ours.book(move |book| book.import(&invitation, false)?.answer().map(|_| ()))
        .await
        .unwrap();
    theirs.ask(json!({ "do": "say", "text": "a first from the owner" }));
    theirs.ask(json!({ "do": "note", "title": "Owner notes" }));

    let settings = JsValue::from(&json!({
        "bootstrap": [format!("127.0.0.1:{}", theirs.port)], "bind_host": "127.0.0.1",
    }));
    ours.network.configure(Some(&settings)).await.unwrap();
    until!("the owner is read", ours, theirs, {
        ours.sources().await == ["Owner notes"]
            && ours.messages().await == ["a first from the owner"]
    });

    let note = json!({ "provider": "manual", "account": "me", "external_id": "ours",
                       "kind": "document", "title": "Maintainer notes",
                       "project_ids": [project], "fragments": [{ "text": "ours body" }] });
    ours.store.ingest(Some(&note), "user", false).await.unwrap();
    ours.say(&project, "from the maintainer").await;
    until!("the maintainer is read", ours, theirs, {
        let state = theirs.ask(json!({ "do": "state" }));
        strings(&state["sources"]) == ["Maintainer notes", "Owner notes"]
            && strings(&state["messages"]) == ["a first from the owner", "from the maintainer"]
    });
    until!("both confirm everything", ours, theirs, {
        let state = theirs.ask(json!({ "do": "state" }));
        synced(&ours.status().await) && synced(&state)
    });
    assert_eq!(ours.status().await["error"], Value::Null);
    assert_eq!(theirs.ask(json!({ "do": "state" }))["error"], Value::Null);

    // A hint travels each way, and only the hub that receives it counts it.
    let sent = theirs.ask(json!({ "do": "announce", "version": "2.0.0" }));
    assert_eq!(sent["announced"].as_f64(), Some(1.0), "{sent}");
    until!(
        "hinted here",
        ours,
        theirs,
        generation(&module).await == 1.0
    );
    let path = "/api/internal/update-hint/announce";
    let version = Some(json!({ "version": "2.0.1" }));
    let sent = hint_route(&module, "POST", path, version).await;
    assert_eq!(sent["announced"].as_f64(), Some(1.0), "{sent}");
    // The announcement offers by itself: neither hub ticks here, and the timer is ten seconds away.
    let announced = Instant::now();
    while theirs.ask(json!({ "do": "hinted" }))["generation"].as_f64() != Some(1.0) {
        assert!(announced.elapsed() < Duration::from_secs(4), "not offered");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(generation(&module).await, 1.0);

    // Each side loses a message it had received: only the positions tell that it is missing.
    ours.say(&project, "later from the maintainer").await;
    theirs.ask(json!({ "do": "say", "text": "z later from the owner" }));
    until!("four messages", ours, theirs, {
        let state = theirs.ask(json!({ "do": "state" }));
        strings(&state["messages"]).len() == 4 && ours.messages().await.len() == 4
    });
    ours.texts(
        "DELETE FROM shared_events WHERE payload->>'text'='a first from the owner' RETURNING id \
         AS text",
    )
    .await;
    assert_eq!(ours.messages().await.len(), 3);
    assert_eq!(ours.network.reconcile().await.unwrap(), 1);
    until!(
        "ours is restored",
        ours,
        theirs,
        ours.messages().await.len() == 4
    );

    theirs.ask(json!({ "do": "forget", "text": "from the maintainer" }));
    // Without an answer to its `positions_request` 1.0.3 waits five seconds and drops the peer.
    let asked = Instant::now();
    assert_eq!(theirs.ask(json!({ "do": "reconcile" }))["online"], 1);
    assert!(asked.elapsed() < Duration::from_secs(4));
    // Nor is the connection closed by either side: it comes back on its own, so only now it shows.
    assert_eq!(ours.status().await["error"], Value::Null);
    until!("theirs is restored", ours, theirs, {
        let state = theirs.ask(json!({ "do": "state" }));
        strings(&state["messages"]).len() == 4
    });

    // A frame still being answered when its project is paused is refused, and closes the
    // connection with an error, here as in 1.0.3.
    until!("quiet", ours, theirs, {
        let state = theirs.ask(json!({ "do": "state" }));
        synced(&ours.status().await) && synced(&state)
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    ours.pause_tool(&module, &project, true).await;
    // The connections were opened with that project: they close with the change of topics,
    // before anything is offered on them and refused.
    assert_eq!(ours.status().await["connected_peers"], 0);
    assert_eq!(ours.status().await["error"], Value::Null);
    until!("paused", ours, theirs, {
        ours.status().await["projects"] == 0
            && theirs.ask(json!({ "do": "state" }))["connected"] == 0
    });
    theirs.ask(json!({ "do": "say", "text": "while paused" }));
    assert_eq!(ours.messages().await.len(), 4);
    ours.pause_tool(&module, &project, false).await;
    until!("resumed", ours, theirs, ours.messages().await.len() == 5);

    // Off, on again, and a message said meanwhile.
    switches.sharing_off.store(true, Ordering::SeqCst);
    module.modules_changed(ModuleId::Sharing).await.unwrap();
    assert_eq!(ours.status().await["connected_peers"], 0);
    theirs.ask(json!({ "do": "say", "text": "while off" }));
    ours.network.tick().await;
    assert_eq!(ours.messages().await.len(), 5);
    switches.sharing_off.store(false, Ordering::SeqCst);
    module.modules_changed(ModuleId::Sharing).await.unwrap();
    until!(
        "switched on",
        ours,
        theirs,
        ours.messages().await.len() == 6
    );

    // As a backup does: stopped, and taken up again.
    module.pause().await.unwrap();
    module.pause().await.unwrap();
    assert_eq!(ours.status().await["connected_peers"], 0);
    theirs.ask(json!({ "do": "say", "text": "during the backup" }));
    module.resume().await.unwrap();
    until!(
        "after the backup",
        ours,
        theirs,
        ours.messages().await.len() == 7
    );

    // A restored hub stays off the network until it is released.
    ours.network.stop().await;
    let pending = Secret::new(JsValue::Bool(true));
    ours.context
        .vault
        .save("p2p-reconcile-pending", &pending)
        .unwrap();
    ours.network.resume().await;
    assert!(!ours.network.enabled());
    assert_eq!(ours.status().await["connected_peers"], 0);
    let released = ours.network.resume_network().await.unwrap().to_serde();
    assert_eq!(released, json!({ "resumed": true }));
    assert!(!ours.context.vault.has("p2p-reconcile-pending").unwrap());
    theirs.ask(json!({ "do": "say", "text": "after the release" }));
    until!("released", ours, theirs, ours.messages().await.len() == 8);

    // Closed, and then a new start that connects on its own. Whoever stops the hub gives the
    // network three seconds.
    assert_eq!(ours.status().await["connected_peers"], 1);
    let closing = Instant::now();
    module.close().await.unwrap();
    eprintln!("closed: {:?}", closing.elapsed());
    assert!(closing.elapsed() < Duration::from_secs(3));
    assert_eq!(ours.status().await["connected_peers"], 0);
    let again = Sharing::connected(ours.store.clone(), Arc::new(Wake::default()), None);
    theirs.ask(json!({ "do": "say", "text": "after the restart" }));
    again.prepare().await.unwrap();
    until!("kept", ours, theirs, ours.messages().await.len() == 9);
    let ours = Ours {
        network: again.network().unwrap().clone(),
        ..ours
    };

    theirs.ask(json!({ "do": "revoke", "member": member }));
    until!("revoked", ours, theirs, {
        let id = project.clone();
        ours.book(move |book| book.member(&id, false).map(|_| ()))
            .await
            .is_err()
    });

    again.close().await.unwrap();
    assert_eq!(ours.status().await["connected_peers"], 0);
    // Windows does not remove the files of a memory that is still open.
    ours.context.db.close();
    fs::remove_dir_all(directory).unwrap();
}

/// An extension whose round of an update does not end while `held`.
#[derive(Default)]
struct Held {
    held: AtomicBool,
    waiting: AtomicBool,
    release: tokio::sync::Notify,
    rounds: AtomicUsize,
}

impl Extension for Held {
    fn topics(&self) -> Reply<'_, Vec<ExtensionTopic>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn connected(&self, _: Peer) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn exchange<'a>(&'a self, _: &'a Peer) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn frame<'a>(&'a self, _: &'a Peer, _: ReceivedFrame) -> Reply<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn disconnected(&self, _: Peer) {}
    fn tick(&self, _: Vec<Peer>) -> Reply<'_, ()> {
        Box::pin(async {
            self.rounds.fetch_add(1, Ordering::SeqCst);
            if self.held.load(Ordering::SeqCst) {
                self.waiting.store(true, Ordering::SeqCst);
                self.release.notified().await;
            }
            Ok(())
        })
    }
    fn reconcile_projects(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn restore(&self) -> Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// 1.0.3 leaves the network stopped here: it remembers the pause only once the stop ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_cut_by_its_deadline_is_undone_by_the_resume() {
    let directory = std::env::temp_dir().join(format!("hub-pause-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&directory).unwrap();
    let directory = directory.canonicalize().unwrap();
    let context = context(&directory, Arc::new(Toggle::default()), Arc::new(Quiet));
    let store = Store::new(context.clone());
    let extension = Arc::new(Held::default());
    let module = Sharing::connected(
        store.clone(),
        Arc::new(Wake::default()),
        Some(extension.clone()),
    );
    let network = module.network().unwrap().clone();
    let ours = Ours {
        context,
        store,
        network,
    };
    let project = uuid::Uuid::new_v4().to_string();
    ours.book(move |book| {
        book.sql.query(
            "INSERT INTO entities(id,kind,title,data) VALUES($1,'project','Synthetic','{}')",
            &[project.as_str().into()],
        )?;
        book.create(&project).map(|_| ())
    })
    .await
    .unwrap();
    // The only node is a closed port of this machine.
    let settings = JsValue::from(&json!({
        "bootstrap": ["127.0.0.1:1"], "bind_host": "127.0.0.1",
    }));
    ours.network.configure(Some(&settings)).await.unwrap();
    assert_eq!(ours.status().await["projects"], 1);

    extension.held.store(true, Ordering::SeqCst);
    let network = ours.network.clone();
    let update = tokio::spawn(async move { network.tick().await });
    while !extension.waiting.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The stop waits for the update in flight, and whoever asked gives up before it ends.
    let paused = tokio::time::timeout(Duration::from_millis(200), module.pause()).await;
    assert!(paused.is_err(), "the pause did not wait for the update");
    // As a backup does: it resumes at once, with that update still running.
    let release = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        extension.held.store(false, Ordering::SeqCst);
        extension.release.notify_one();
    };
    let (resumed, ()) = tokio::join!(module.resume(), release);
    resumed.unwrap();
    update.await.unwrap();

    let (rounds, started) = (extension.rounds.load(Ordering::SeqCst), Instant::now());
    while extension.rounds.load(Ordering::SeqCst) == rounds || ours.status().await["projects"] != 1
    {
        assert!(started.elapsed() < Duration::from_secs(20), "stopped");
        tokio::time::sleep(Duration::from_millis(100)).await;
        ours.network.tick().await;
    }
    module.close().await.unwrap();
    ours.context.db.close();
    fs::remove_dir_all(directory).unwrap();
}
