//! What a worker starts leaves with it, in every system. Needs `node`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{environment, is_there, launcher, prepare, processes};
use hub_fleet::fleet::{Fleet, Observer, Start, Timing};
use hub_fleet::status::{Cli, State, Status};
use serde_json::json;

type Later<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

struct Nobody;

impl Observer for Nobody {
    fn changed(&self, _: Status) -> Later<'_, Result<(), ()>> {
        Box::pin(async { Ok(()) })
    }
    fn born(&self, _: u32) -> Later<'_, Option<String>> {
        Box::pin(async { None })
    }
}

/// A worker that is free, does not listen when it is told to leave and has started another program.
fn worker() -> (PathBuf, tokio::runtime::Runtime, Fleet) {
    let folder = std::env::temp_dir().join(format!("hub-fleet-{}", uuid::Uuid::new_v4()));
    prepare(&folder);
    let init = json!({ "type": "system", "subtype": "init", "session_id": "$session" });
    let result = json!({ "type": "result", "subtype": "success", "session_id": "$session" });
    let steps = json!([[
        ["stubborn"], ["child"], ["wait", { "type": "user" }], ["say", init], ["say", result],
        ["wait", { "type": "user" }], ["say", { "type": "assistant", "session_id": "$session", "message": { "id": "m", "content": [{ "type": "text", "text": "ñandú" }] } }], ["say", result],
    ]]);
    fs::write(folder.join("steps.json"), steps.to_string()).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let fleet = Fleet::new(launcher(), Arc::new(Nobody), Timing::default());
    let start = Start {
        id: "uno".into(),
        cli: Cli::Claude,
        folder: folder.join("work"),
        model: "some-model".into(),
        effort: None,
        prompt: "First \"message\" with 100% ñ & more".into(),
        resumes: None,
        silent: false,
        environment: environment(&folder, "ours"),
    };
    runtime.block_on(async {
        fleet.start(start).await.unwrap();
        until(&fleet, State::Idle).await;
    });
    assert_eq!(processes(&folder, "ours").len(), 2);
    assert!(processes(&folder, "ours").into_iter().all(is_there));
    (folder, runtime, fleet)
}

async fn until(fleet: &Fleet, state: State) {
    let limit = Instant::now() + Duration::from_secs(20);
    while fleet.status("uno").unwrap().state != state {
        assert!(Instant::now() < limit, "{:?}", fleet.status("uno"));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn a_worker_that_stops_takes_everything_it_started() {
    let (folder, runtime, fleet) = worker();
    runtime.block_on(async {
        fleet.send("uno", "Second").await.unwrap();
        until(&fleet, State::Idle).await;
        let items = fleet.activity("uno", 0).unwrap();
        assert_eq!(items["items"][2]["text"], "ñandú");
        let status = fleet.stop("uno").await.unwrap();
        assert_eq!(status.state, State::Stopped, "{status:?}");
        assert_eq!(status.known.cleanup_state, Some("complete"));
        assert_eq!(status.known.hub_signal, Some("SIGTERM"));
        assert!(fleet.is_gone("uno"));
        assert!(fleet.close().await.is_empty());
    });
    let left: Vec<i32> = processes(&folder, "ours");
    assert!(!left.iter().any(|process| is_there(*process)), "{left:?}");
    drop(runtime);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_hub_that_dies_leaves_no_worker_behind() {
    let (folder, runtime, fleet) = worker();
    // Everything that held them goes at once, without a word to the program.
    runtime.shutdown_background();
    drop(fleet);
    let limit = Instant::now() + Duration::from_secs(10);
    let there = || processes(&folder, "ours").into_iter().any(is_there);
    while there() {
        assert!(Instant::now() < limit, "still there");
        std::thread::sleep(Duration::from_millis(50));
    }
    fs::remove_dir_all(folder).unwrap();
}
