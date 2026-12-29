use std::time::Duration;

use peeroxide::{JoinOpts, KeyPair, SwarmConfig, spawn as spawn_swarm};
use peeroxide_dht::hyperdht::{HyperDhtConfig, spawn as spawn_dht};
use peeroxide_dht::rpc::DhtConfig;

fn local_dht(bootstrap: Vec<String>) -> HyperDhtConfig {
    let mut dht = DhtConfig::default();
    dht.bootstrap = bootstrap;
    dht.port = 0;
    dht.host = "127.0.0.1".to_owned();
    dht.firewalled = false;
    dht.ephemeral = Some(false);
    let mut config = HyperDhtConfig::default();
    config.dht = dht;
    config
}

async fn incoming_topics(
    receiver_seed: u8,
    connector_seed: u8,
) -> Result<Vec<[u8; 32]>, Box<dyn std::error::Error>> {
    let runtime = libudx::UdxRuntime::new()?;
    let (_, bootstrap, _) = spawn_dht(&runtime, local_dht(Vec::new())).await?;
    let bootstrap = vec![format!("127.0.0.1:{}", bootstrap.local_port().await?)];
    let shared = [0xb3; 32];
    let unrelated = [0xab; 32];

    let mut receiver_config = SwarmConfig::default();
    receiver_config.dht = local_dht(bootstrap.clone());
    receiver_config.key_pair = Some(KeyPair::from_seed([receiver_seed; 32]));
    let (_, receiver, mut receiver_connections) = spawn_swarm(receiver_config).await?;

    let mut both = JoinOpts::default();
    both.server = true;
    both.client = true;
    receiver.join(shared, both).await?;
    let mut client_only = JoinOpts::default();
    client_only.server = false;
    client_only.client = true;
    receiver.join(unrelated, client_only).await?;
    receiver.flush().await?;

    let mut connector_config = SwarmConfig::default();
    connector_config.dht = local_dht(bootstrap);
    connector_config.key_pair = Some(KeyPair::from_seed([connector_seed; 32]));
    let (_, connector, _connector_connections) = spawn_swarm(connector_config).await?;
    let mut connector_mode = JoinOpts::default();
    connector_mode.server = false;
    connector_mode.client = true;
    connector.join(shared, connector_mode).await?;
    connector.flush().await?;

    let connection = tokio::time::timeout(Duration::from_secs(30), receiver_connections.recv())
        .await?
        .ok_or("receiver connection channel closed")?;
    let topics = connection.topics.clone();
    receiver.destroy().await?;
    connector.destroy().await?;
    Ok(topics)
}

#[tokio::test]
async fn incoming_peer_does_not_inherit_unrelated_client_topics_in_either_key_order() {
    for (receiver, connector) in [(1, 2), (2, 1)] {
        let topics = tokio::time::timeout(
            Duration::from_secs(45),
            incoming_topics(receiver, connector),
        )
        .await
        .expect("topic attribution test timed out")
        .expect("topic attribution test failed");
        assert!(
            topics.is_empty(),
            "incoming peer inherited topics in key order {receiver}-{connector}: {topics:?}"
        );
    }
}
