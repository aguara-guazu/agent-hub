//! One end of the trial of `tests/nat`: joins a topic and trades a hello and a large frame with
//! whoever it finds there.
#![allow(clippy::print_stdout, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hub_js::JsValue;
use hub_net::{HubNetwork, Identity, NetworkConfig, NetworkTopic, authenticate_connection};
use peeroxide::SwarmConnection;
use serde_json::json;

const LARGE: usize = 1_100_000;

async fn meet(
    connection: SwarmConnection,
    identity: Identity,
    own: [u8; 32],
    name: String,
    met: Arc<AtomicBool>,
) {
    let initiator = connection.is_initiator;
    let mut session = match authenticate_connection(connection, &identity, own, &[]).await {
        Ok(session) => session,
        Err(error) => return println!("{{\"event\":\"refused\",\"error\":{:?}}}", error.message),
    };
    let probe = json!({ "type": "ih_probe", "payload": "R".repeat(LARGE) });
    if let Err(error) = session.send(&JsValue::from(&probe)).await {
        return println!("{{\"event\":\"unsent\",\"error\":{:?}}}", error.message);
    }
    while let Ok(Some(frame)) = session.next_frame().await {
        let field = |name: &str| frame.value.get(name).and_then(JsValue::as_str_units);
        let length = field("payload").map(|payload| payload.units().len());
        if length == Some(LARGE) {
            met.store(true, Ordering::Relaxed);
            println!("{{\"event\":\"connected\",\"name\":{name:?},\"initiator\":{initiator}}}");
        }
    }
    println!("{{\"event\":\"disconnected\"}}");
}

#[tokio::main]
async fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [bootstrap, bind, topic, server, client, name] = arguments.try_into().unwrap();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_env("NAT_LOG"))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let mut network = HubNetwork::start(NetworkConfig {
        bootstrap: vec![bootstrap],
        bind_host: bind,
        max_peers: 8,
    })
    .await
    .unwrap();
    let topic = NetworkTopic {
        topic: hex::decode(topic).unwrap().try_into().unwrap(),
        server: server == "1",
        client: client == "1",
    };
    network
        .reconcile_topics(std::slice::from_ref(&topic))
        .await
        .unwrap();
    println!("{{\"event\":\"ready\",\"name\":{name:?}}}");
    let own = network.public_key();
    let identity = hub_net::identity(None, &name).unwrap();
    let met = Arc::new(AtomicBool::new(false));
    // The app looks a channel up again every three seconds while it waits to enter.
    let mut again = tokio::time::interval(Duration::from_secs(3));
    again.tick().await;
    loop {
        tokio::select! {
            connection = network.next_connection() => {
                let connection = connection.unwrap();
                tokio::spawn(meet(connection, identity.clone(), own, name.clone(), met.clone()));
            }
            _ = again.tick(), if !met.load(Ordering::Relaxed) => {
                network.reconcile_topics(&[]).await.unwrap();
                network.reconcile_topics(std::slice::from_ref(&topic)).await.unwrap();
                println!("{{\"event\":\"again\"}}");
            }
        }
    }
}
