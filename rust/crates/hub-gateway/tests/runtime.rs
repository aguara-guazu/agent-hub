#![allow(clippy::unwrap_used)]

//! The pool against servers of the SDK 1.30.0. Needs `node` and the repository `node_modules`.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hub_gateway::runtime::{
    CallTrace, ConnectionPool, PoolCallRecord, PoolOptions, UpstreamErrorKind, default_runtimes,
    result_text,
};
use hub_gateway::secrets::SecretResolver;
use hub_gateway::spec::UpstreamSpec;
use hub_js::JsValue;
use serde_json::json;

fn repository() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn stdio(slug: &str, env: &str) -> UpstreamSpec {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../hub-mcp/tests/fixtures/sdk-server.mjs");
    UpstreamSpec::from_snapshot(&json!({
        "slug": slug,
        "transport": "stdio",
        "command": "node",
        "args": [fixture],
        "env": { "REPOSITORY": repository(), "MARK": env },
    }))
}

fn pool(clock: Arc<AtomicU64>, records: Arc<Mutex<Vec<PoolCallRecord>>>) -> Arc<ConnectionPool> {
    let resolver = Arc::new(SecretResolver::new(Vec::new()));
    Arc::new(ConnectionPool::new(
        default_runtimes(resolver, None),
        PoolOptions {
            clock: Box::new(move || clock.load(Ordering::Relaxed)),
            on_call: Some(Box::new(move |record| {
                records.lock().unwrap().push(record);
                Box::pin(async {})
            })),
            ..PoolOptions::default()
        },
    ))
}

fn arguments() -> JsValue {
    hub_js::parse(r#"{"text":"synthetic"}"#).unwrap()
}

#[tokio::test]
async fn connections_are_reused_until_the_spec_changes() {
    let records = Arc::default();
    let pool = pool(Arc::default(), Arc::clone(&records));
    let spec = stdio("fixture", "one");
    let first = pool.get("agent", &spec).await.unwrap();
    assert!(Arc::ptr_eq(
        &first,
        &pool.get("agent", &spec).await.unwrap()
    ));
    assert!(!Arc::ptr_eq(
        &first,
        &pool.get("other", &spec).await.unwrap()
    ));

    let result = pool
        .call_tool(
            "agent",
            &spec,
            "echo",
            arguments(),
            None,
            CallTrace::default(),
        )
        .await
        .unwrap();
    assert!(!result.is_error && result_text(&result).contains("synthetic"));
    // An error answered by the server keeps the connection.
    let unknown = pool
        .call_tool(
            "agent",
            &spec,
            "tasked",
            arguments(),
            None,
            CallTrace::default(),
        )
        .await;
    assert!(first.is_alive(), "{unknown:?}");

    let changed = stdio("fixture", "two");
    assert_eq!(
        pool.reconcile("agent", std::slice::from_ref(&changed))
            .await,
        ["fixture"]
    );
    assert!(!first.is_alive());
    assert!(pool.connected_slugs("agent").is_empty());
    assert_eq!(pool.connected_slugs("other"), ["fixture"]);
    pool.close().await;

    let records = records.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].args_digest.len(), records[1].args_digest.len());
    assert!(records.iter().all(|x| !x.error.contains("synthetic")));
}

#[tokio::test]
async fn a_failing_upstream_cools_down_without_breaking_the_listing() {
    let clock = Arc::new(AtomicU64::new(1000));
    let pool = pool(Arc::clone(&clock), Arc::default());
    let broken = UpstreamSpec::from_snapshot(&json!({
        "slug": "broken", "transport": "stdio", "command": "/nonexistent-hub-command",
    }));
    let unsupported = UpstreamSpec::from_snapshot(&json!({ "slug": "odd", "transport": "sse" }));
    let listing = pool
        .list_tools(
            "agent",
            &[broken.clone(), stdio("fixture", "one"), unsupported],
        )
        .await;
    assert_eq!(listing.tools.len(), 1);
    assert_eq!(listing.tools[0].0, "fixture");
    assert_eq!(
        listing.errors,
        [
            (
                "broken".to_owned(),
                "no se pudo conectar: Error: spawn /nonexistent-hub-command ENOENT".to_owned()
            ),
            (
                "odd".to_owned(),
                "transporte 'sse' sin runtime disponible".to_owned()
            ),
        ]
    );
    let waiting = pool.get("agent", &broken).await.err().unwrap();
    assert!(
        waiting
            .reason
            .starts_with("upstream en espera tras un fallo: ")
    );
    clock.store(31_000, Ordering::Relaxed);
    let retried = pool.get("agent", &broken).await.err().unwrap();
    assert!(retried.reason.starts_with("no se pudo conectar: "));
    assert_eq!(
        retried.kind,
        UpstreamErrorKind::Connect {
            suppress_cooldown: false
        }
    );
    pool.close().await;
}
