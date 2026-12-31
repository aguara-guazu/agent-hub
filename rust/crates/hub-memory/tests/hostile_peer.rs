//! A member of a shared project that writes frames nobody asked for, on a DHT of this machine only.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{context, fixtures, repository};
use hub_contracts::modules::ModuleId;
use hub_js::JsValue;
use hub_memory::jobs::Wake;
use hub_memory::sharing::network::{Extension, ExtensionTopic, Peer, SharedNetwork};
use hub_memory::sharing::operations::Sharing;
use hub_memory::sharing::projects::Book;
use hub_memory::sql::write;
use hub_memory::store::Store;
use hub_memory::{Clock as _, Context, Error, Module as _, Reply, Signals, Switches, SystemClock};
use hub_net::ReceivedFrame;
use hub_store::Secret;
use serde_json::json;

struct Quiet;

impl Signals for Quiet {
    fn changed(&self, _: &'static str) {}
    fn wake_jobs(&self) {}
    fn sharing_dirty(&self) {}
}

struct On;

impl Switches for On {
    fn enabled(&self, _: ModuleId) -> bool {
        true
    }
    fn collaboration(&self) -> bool {
        true
    }
}

/// A step that never ends says which one it is.
async fn within<T>(step: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(90), work)
        .await
        .unwrap_or_else(|_| panic!("{step} did not end"))
}

/// The reference program of 1.0.3, used here for its DHT alone.
struct Dht {
    child: Child,
    port: u64,
    scratch: PathBuf,
}

impl Dht {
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
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let started: serde_json::Value = serde_json::from_str(&line).unwrap();
        Self {
            port: started["port"].as_u64().unwrap(),
            child,
            scratch,
        }
    }
}

impl Drop for Dht {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

/// Writes the frame it holds on every round, to whoever is connected.
#[derive(Default)]
struct Hostile {
    frame: Mutex<Option<JsValue>>,
}

impl Extension for Hostile {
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
    fn tick(&self, peers: Vec<Peer>) -> Reply<'_, ()> {
        Box::pin(async move {
            let frame = self.frame.lock().unwrap().clone();
            if let Some(frame) = frame {
                for peer in peers {
                    let _ = peer.send(&frame).await;
                }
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

struct Hub {
    directory: PathBuf,
    context: Context,
    module: Sharing,
    network: SharedNetwork,
}

impl Hub {
    fn start(seed: u8, extension: Option<Arc<dyn Extension>>) -> Self {
        let directory = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("hub-hostile-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let context = context(&directory, Arc::new(On), Arc::new(Quiet));
        let seed = URL_SAFE_NO_PAD.encode([seed; 32]);
        let stored = Secret::new(JsValue::from(&json!({ "seed": seed, "name": "synthetic" })));
        context.vault.save("sharing-identity", &stored).unwrap();
        let store = Store::new(context.clone());
        let module = Sharing::connected(store, Arc::new(Wake::default()), extension);
        let network = module.network().unwrap().clone();
        Self {
            directory,
            context,
            module,
            network,
        }
    }

    async fn book<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Book<'_, '_>) -> Result<T, Error> + Send + 'static,
    ) -> T {
        let (vault, now) = (self.context.vault.clone(), SystemClock.now_ms());
        write(&self.context.db, move |sql| {
            work(&Book {
                sql,
                vault: &vault,
                now_ms: now,
            })
        })
        .await
        .unwrap()
    }

    async fn events(&self) -> Vec<String> {
        write(&self.context.db, |sql| {
            let rows = sql.query("SELECT id FROM shared_events ORDER BY id", &[])?;
            Ok::<_, Error>(
                rows.iter()
                    .map(|row| hub_memory::sql::text(row, "id"))
                    .collect(),
            )
        })
        .await
        .unwrap()
    }

    async fn stop(self) {
        self.module.close().await.unwrap();
        self.context.db.close();
        let _ = fs::remove_dir_all(self.directory);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_writes_what_nobody_asked_for_is_cut_off() {
    let dht = within(
        "the start of the DHT",
        tokio::task::spawn_blocking(Dht::start),
    )
    .await
    .unwrap();
    let owner = Hub::start(2, None);
    let hostile = Arc::new(Hostile::default());
    let member = Hub::start(3, Some(hostile.clone()));

    let who = member.book(|book| book.identity()).await;
    let public = who.public().clone();
    let project = uuid::Uuid::new_v4().to_string();
    let id = project.clone();
    write(&owner.context.db, move |sql| {
        sql.query(
            "INSERT INTO entities(id,kind,title,data) VALUES($1,'project','Synthetic','{}')",
            &[id.into()],
        )?;
        Ok::<_, Error>(())
    })
    .await
    .unwrap();
    let id = project.clone();
    let packet = owner
        .book(move |book| {
            book.create(&id)?;
            book.change_member(&id, &public, "maintainer", false, false)
        })
        .await;
    member
        .book(move |book| book.import(&packet, false)?.answer().map(|_| ()))
        .await;
    let settings = JsValue::from(&json!({
        "bootstrap": [format!("127.0.0.1:{}", dht.port)], "bind_host": "127.0.0.1",
    }));
    for (name, hub) in [("the owner", &owner), ("the member", &member)] {
        within(
            &format!("the start of {name}"),
            hub.network.configure(Some(&settings)),
        )
        .await
        .unwrap();
    }
    let started = Instant::now();
    while owner.network.peers().is_empty() || member.network.peers().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(30), "no connection");
        tokio::time::sleep(Duration::from_millis(200)).await;
        within("a round of the owner", owner.network.tick()).await;
        within("a round of the member", member.network.tick()).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = owner.events().await;

    let other = uuid::Uuid::new_v4().to_string();
    let cases = [
        (
            "Cursor no enviado",
            json!({ "type": "pull", "project": project, "after": 999_999 }),
        ),
        (
            "Página no solicitada",
            json!({ "type": "page", "project": project, "cursor": 0, "rows": [] }),
        ),
        (
            "Proyecto no anunciado",
            json!({ "type": "offer", "packet": { "genesis": { "id": other } } }),
        ),
        (
            "Proyecto no anunciado",
            json!({ "type": "pull", "project": other, "after": 0 }),
        ),
    ];
    for (refusal, frame) in cases {
        *hostile.frame.lock().unwrap() = Some(JsValue::from(&frame));
        let expected = format!("Conexión cerrada: {refusal}");
        let started = Instant::now();
        let mut seen = serde_json::Value::Null;
        // A later connection clears the error, so it is looked at while the frame is written.
        while seen != json!(expected) {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "{frame}: {seen}"
            );
            within("a hostile round", member.network.tick()).await;
            for _ in 0..10 {
                seen = owner.network.status().await.unwrap().to_serde()["error"].clone();
                if seen == json!(expected) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            within("a round after the refusal", owner.network.tick()).await;
        }
        eprintln!("{refusal}: {:?}", started.elapsed());
        assert_eq!(owner.events().await, before, "{frame}");
    }

    within("the end of the member", member.stop()).await;
    within("the end of the owner", owner.stop()).await;
}
