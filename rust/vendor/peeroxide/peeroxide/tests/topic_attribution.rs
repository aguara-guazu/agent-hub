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

#[tokio::test]
async fn connected_peer_topics_follow_later_discovery_and_leave() {
    let runtime = libudx::UdxRuntime::new().expect("runtime");
    let (_, bootstrap, _) = spawn_dht(&runtime, local_dht(Vec::new()))
        .await
        .expect("bootstrap");
    let bootstrap = vec![format!(
        "127.0.0.1:{}",
        bootstrap.local_port().await.expect("bootstrap port")
    )];
    let project = [0xc1; 32];
    let channel = [0xc2; 32];

    let mut receiver_config = SwarmConfig::default();
    receiver_config.dht = local_dht(bootstrap.clone());
    receiver_config.key_pair = Some(KeyPair::from_seed([1; 32]));
    let (_, receiver, mut receiver_connections) =
        spawn_swarm(receiver_config).await.expect("receiver");
    let mut receiver_project = JoinOpts::default();
    receiver_project.server = true;
    receiver_project.client = false;
    receiver
        .join(project, receiver_project)
        .await
        .expect("receiver project");

    let mut connector_config = SwarmConfig::default();
    connector_config.dht = local_dht(bootstrap);
    connector_config.key_pair = Some(KeyPair::from_seed([2; 32]));
    let (_, connector, _connector_connections) =
        spawn_swarm(connector_config).await.expect("connector");
    let mut connector_project = JoinOpts::default();
    connector_project.server = false;
    connector_project.client = true;
    connector
        .join(project, connector_project)
        .await
        .expect("connector project");

    let connection = tokio::time::timeout(Duration::from_secs(30), receiver_connections.recv())
        .await
        .expect("connection timeout")
        .expect("connection channel");
    assert!(connection.current_topics().is_empty());
    let mut updates = connection.topic_updates();

    let mut channel_server = JoinOpts::default();
    channel_server.server = true;
    channel_server.client = false;
    connector
        .join(channel, channel_server)
        .await
        .expect("channel announce");
    connector.flush().await.expect("channel announce flush");
    let mut channel_client = JoinOpts::default();
    channel_client.server = false;
    channel_client.client = true;
    receiver
        .join(channel, channel_client)
        .await
        .expect("channel lookup");
    receiver.flush().await.expect("channel lookup flush");
    tokio::time::timeout(Duration::from_secs(10), updates.changed())
        .await
        .expect("topic addition timeout")
        .expect("topic watcher closed");
    assert_eq!(connection.current_topics(), vec![channel]);

    receiver.leave(channel).await.expect("leave channel");
    tokio::time::timeout(Duration::from_secs(10), updates.changed())
        .await
        .expect("topic removal timeout")
        .expect("topic watcher closed");
    assert!(connection.current_topics().is_empty());

    receiver.destroy().await.expect("destroy receiver");
    connector.destroy().await.expect("destroy connector");
}

/// Relays datagrams between one client and the server, holding back what the
/// server sends for `delay`.
async fn delayed_path(
    server_port: u16,
    delay: Duration,
) -> std::io::Result<(std::net::SocketAddr, tokio::task::JoinHandle<()>)> {
    let socket = std::sync::Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?);
    let address = socket.local_addr()?;
    let server = std::net::SocketAddr::from(([127, 0, 0, 1], server_port));
    let relay = tokio::spawn(async move {
        let mut buffer = vec![0; 65_536];
        let mut client = None;
        while let Ok((length, from)) = socket.recv_from(&mut buffer).await {
            if from != server {
                client = Some(from);
                let _ = socket.send_to(&buffer[..length], server).await;
            } else if let Some(client) = client {
                let (socket, datagram) = (socket.clone(), buffer[..length].to_vec());
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = socket.send_to(&datagram, client).await;
                });
            }
        }
    });
    Ok((address, relay))
}

/// The larger key dials back whoever reaches it. That dial fails, and the peer is on no topic,
/// before the slow connection it accepted is up.
#[tokio::test]
async fn topics_reach_a_connection_that_opened_after_its_dial_back_failed() {
    let runtime = libudx::UdxRuntime::new().expect("runtime");
    let (_, bootstrap_node, _) = spawn_dht(&runtime, local_dht(Vec::new()))
        .await
        .expect("bootstrap");
    let bootstrap = vec![format!(
        "127.0.0.1:{}",
        bootstrap_node.local_port().await.expect("bootstrap port")
    )];
    let channel = [0xd2; 32];
    let (smaller, larger) = {
        let mut keys = [KeyPair::from_seed([1; 32]), KeyPair::from_seed([2; 32])];
        keys.sort_by_key(|key| key.public_key);
        let [smaller, larger] = keys;
        (smaller, larger)
    };

    let mut receiver_config = SwarmConfig::default();
    receiver_config.dht = local_dht(bootstrap.clone());
    receiver_config.key_pair = Some(larger);
    let (_, receiver, mut receiver_connections) =
        spawn_swarm(receiver_config).await.expect("receiver");
    receiver
        .join([0xd1; 32], JoinOpts::default())
        .await
        .expect("receiver topic");
    receiver.flush().await.expect("receiver topic flush");
    let receiver_key = receiver.key_pair().public_key;
    let receiver_port = receiver.dht().local_port().await.expect("receiver port");

    let (_, client, _) = spawn_dht(&runtime, local_dht(bootstrap))
        .await
        .expect("client");
    client.bootstrapped().await.expect("client bootstrap");
    let (path, relay) = delayed_path(receiver_port, Duration::from_millis(400))
        .await
        .expect("path");
    let _dialed = tokio::time::timeout(
        Duration::from_secs(10),
        client.connect_to(&smaller, receiver_key, path, &runtime),
    )
    .await
    .expect("dial timeout")
    .expect("dial");
    let connection = tokio::time::timeout(Duration::from_secs(10), receiver_connections.recv())
        .await
        .expect("connection timeout")
        .expect("connection channel");
    let mut updates = connection.topic_updates();

    client
        .announce(channel, &smaller, &[])
        .await
        .expect("channel announce");
    let mut channel_client = JoinOpts::default();
    channel_client.server = false;
    channel_client.client = true;
    receiver
        .join(channel, channel_client)
        .await
        .expect("channel lookup");
    tokio::time::timeout(Duration::from_secs(10), updates.changed())
        .await
        .expect("topic addition timeout")
        .expect("topic watcher closed");
    assert_eq!(connection.current_topics(), vec![channel]);

    relay.abort();
    receiver.destroy().await.expect("destroy receiver");
    client.destroy().await.expect("destroy client");
}
