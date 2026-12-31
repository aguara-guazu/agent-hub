//! What a worker starts leaves with it, in every system. Needs `node`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{end, environment, is_there, launcher, prepare, processes};
use hub_fleet::fleet::{Fleet, Observer, Start, Timing};
use hub_fleet::status::{Cli, State, Status};
use serde_json::{Value, json};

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

type Ground = (PathBuf, tokio::runtime::Runtime, Fleet);

fn ground(steps: &Value) -> Ground {
    let folder = std::env::temp_dir().join(format!("hub-fleet-{}", uuid::Uuid::new_v4()));
    prepare(&folder);
    fs::write(folder.join("steps.json"), steps.to_string()).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let fleet = Fleet::new(launcher(), Arc::new(Nobody), Timing::default());
    (folder, runtime, fleet)
}

fn start(folder: &Path, id: &str) -> Start {
    Start {
        id: id.into(),
        cli: Cli::Claude,
        folder: folder.join("work"),
        model: "some-model".into(),
        effort: None,
        prompt: "First \"message\" with 100% ñ & more".into(),
        resumes: None,
        silent: false,
        environment: environment(folder, id),
    }
}

/// A worker that is free, does not listen when it is told to leave and has started another program.
fn worker() -> Ground {
    let init = json!({ "type": "system", "subtype": "init", "session_id": "$session" });
    let result = json!({ "type": "result", "subtype": "success", "session_id": "$session" });
    let steps = json!([[
        ["stubborn"], ["child"], ["wait", { "type": "user" }], ["say", init], ["say", result],
        ["wait", { "type": "user" }], ["say", { "type": "assistant", "session_id": "$session", "message": { "id": "m", "content": [{ "type": "text", "text": "ñandú" }] } }], ["say", result],
    ]]);
    let (folder, runtime, fleet) = ground(&steps);
    runtime.block_on(async {
        fleet.start(start(&folder, "uno")).await.unwrap();
        until(&fleet, "uno", State::Idle).await;
    });
    assert_eq!(processes(&folder, "uno").len(), 2);
    assert!(processes(&folder, "uno").into_iter().all(is_there));
    (folder, runtime, fleet)
}

async fn until(fleet: &Fleet, id: &str, state: State) {
    let limit = Instant::now() + Duration::from_secs(20);
    while fleet.status(id).unwrap().state != state {
        assert!(Instant::now() < limit, "{:?}", fleet.status(id));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Free after its first message, twice.
fn plain() -> Value {
    let init = json!({ "type": "system", "subtype": "init", "session_id": "$session" });
    let result = json!({ "type": "result", "subtype": "success", "session_id": "$session" });
    let turn = json!([["wait", { "type": "user" }], ["say", init], ["say", result]]);
    json!([turn, turn])
}

#[test]
fn a_worker_that_stops_takes_everything_it_started() {
    let (folder, runtime, fleet) = worker();
    runtime.block_on(async {
        fleet.send("uno", "Second").await.unwrap();
        until(&fleet, "uno", State::Idle).await;
        let items = fleet.activity("uno", 0).unwrap();
        assert_eq!(items["items"][2]["text"], "ñandú");
        let status = fleet.stop("uno").await.unwrap();
        assert_eq!(status.state, State::Stopped, "{status:?}");
        assert_eq!(status.known.cleanup_state, Some("complete"));
        assert_eq!(status.known.hub_signal, Some("SIGTERM"));
        assert!(fleet.is_gone("uno"));
        assert!(fleet.close().await.is_empty());
    });
    // Linux keeps a killed process until whoever took it in attends to it.
    let limit = Instant::now() + Duration::from_secs(5);
    let mut left = processes(&folder, "uno");
    while !left.is_empty() {
        assert!(Instant::now() < limit, "{left:?}");
        left.retain(|process| is_there(*process));
        std::thread::sleep(Duration::from_millis(20));
    }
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
    let there = || processes(&folder, "uno").into_iter().any(is_there);
    while there() {
        assert!(Instant::now() < limit, "still there");
        std::thread::sleep(Duration::from_millis(50));
    }
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn workers_that_start_together_do_not_hold_each_other() {
    let (folder, runtime, fleet) = ground(&plain());
    let soon = Duration::from_secs(4);
    let ids: Vec<String> = (0..6).map(|number| format!("a{number}")).collect();
    runtime.block_on(async {
        let starts = ids.iter().map(|id| {
            let (fleet, start) = (fleet.clone(), start(&folder, id));
            tokio::spawn(async move { fleet.start(start).await })
        });
        for started in starts.collect::<Vec<_>>() {
            started.await.unwrap().unwrap();
        }
        for id in &ids {
            until(&fleet, id, State::Idle).await;
        }
        // One that falls while the others go on, and begins again.
        let fallen = processes(&folder, "a0")[0];
        end(fallen);
        let seen = tokio::time::timeout(soon, until(&fleet, "a0", State::Failed));
        seen.await.unwrap();
        assert!(!fleet.live_ids().contains("a0"));
        let again = tokio::time::timeout(soon, fleet.start(start(&folder, "a0")));
        again.await.unwrap().unwrap();
        until(&fleet, "a0", State::Idle).await;
        for id in &ids {
            let stopped = tokio::time::timeout(soon, fleet.stop(id)).await;
            let status = stopped.unwrap_or_else(|_| panic!("{id} does not stop"));
            assert_eq!(status.unwrap().state, State::Stopped);
            assert!(fleet.is_gone(id));
        }
    });
    drop(runtime);
    fs::remove_dir_all(folder).unwrap();
}

/// At any moment of a start, whoever ends the worker finds it.
#[test]
fn a_worker_that_is_starting_can_be_stopped() {
    let (folder, runtime, fleet) = ground(&plain());
    runtime.block_on(async {
        for number in 0..40 {
            let id = format!("a{number}");
            let starts = tokio::spawn({
                let (fleet, start) = (fleet.clone(), start(&folder, &id));
                async move { fleet.start(start).await }
            });
            while !fleet.live_ids().contains(&id) {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_micros(200 * number)).await;
            let status = fleet.stop(&id).await.unwrap();
            assert_eq!(status.state, State::Stopped, "{number}: {status:?}");
            let _ = starts.await.unwrap();
            assert_eq!(fleet.status(&id).unwrap().state, State::Stopped);
            assert!(!processes(&folder, &id).into_iter().any(is_there), "{id}");
        }
    });
    drop(runtime);
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_fleet_that_closes_leaves_none_that_was_starting() {
    let (folder, runtime, _) = ground(&plain());
    runtime.block_on(async {
        for number in 0..60 {
            let id = format!("a{number}");
            let fleet = Fleet::new(launcher(), Arc::new(Nobody), Timing::default());
            let starts = tokio::spawn({
                let (fleet, start) = (fleet.clone(), start(&folder, &id));
                async move { fleet.start(start).await }
            });
            if number % 2 == 1 {
                while !fleet.live_ids().contains(&id) {
                    tokio::task::yield_now().await;
                }
            }
            tokio::time::sleep(Duration::from_micros(40 * number)).await;
            assert!(fleet.close().await.is_empty(), "{number}");
            let state = fleet.status(&id).map(|status| status.state);
            assert!(matches!(state, None | Some(State::Stopped)), "{state:?}");
            assert!(!processes(&folder, &id).into_iter().any(is_there), "{id}");
            if state.is_none() {
                let refused = starts.await.unwrap().unwrap_err();
                assert_eq!(refused.0, "fleet_manager_closed");
                assert!(processes(&folder, &id).is_empty());
            }
        }
    });
    drop(runtime);
    fs::remove_dir_all(folder).unwrap();
}
