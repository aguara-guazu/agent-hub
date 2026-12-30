//! A swarm takes its announces back when it leaves a topic and when it stops,
//! and a dial of a key that is gone ends soon.

use std::time::{Duration, Instant};

use libudx::UdxRuntime;
use peeroxide::{JoinOpts, KeyPair, SwarmConfig, spawn as spawn_swarm};
use peeroxide_dht::crypto::hash;
use peeroxide_dht::hyperdht::{HyperDhtConfig, HyperDhtHandle, spawn};
use peeroxide_dht::rpc::DhtConfig;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn local_dht(bootstrap: Vec<String>) -> HyperDhtConfig {
    let mut dht = DhtConfig::default();
    dht.bootstrap = bootstrap;
    dht.port = 0;
    dht.host = "127.0.0.1".to_string();
    dht.firewalled = false;
    dht.ephemeral = Some(false);
    let mut config = HyperDhtConfig::default();
    config.dht = dht;
    config
}

/// A DHT of three nodes, the first of which is its bootstrap.
async fn local_nodes(runtime: &UdxRuntime) -> TestResult<(Vec<HyperDhtHandle>, SwarmConfig)> {
    let (_, first, _) = spawn(runtime, local_dht(vec![])).await?;
    let bootstrap = vec![format!("127.0.0.1:{}", first.local_port().await?)];
    let mut nodes = vec![first];
    for _ in 0..2 {
        let (_, node, _) = spawn(runtime, local_dht(bootstrap.clone())).await?;
        node.bootstrapped().await?;
        nodes.push(node);
    }
    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap);
    // The nodes do not look for it once it has stopped.
    config.dht.dht.ephemeral = Some(true);
    Ok((nodes, config))
}

fn server_only() -> JoinOpts {
    let mut opts = JoinOpts::default();
    opts.client = false;
    opts
}

/// Whether a lookup of `topic` finds `key`.
async fn announced(node: &HyperDhtHandle, topic: [u8; 32], key: &[u8; 32]) -> TestResult<bool> {
    let results = node.lookup(topic).await?;
    let mut peers = results.iter().flat_map(|result| &result.peers);
    Ok(peers.any(|peer| peer.public_key == *key))
}

/// Whether a node of the DHT forwards the handshakes for `key`.
async fn reachable(node: &HyperDhtHandle, key: &[u8; 32]) -> TestResult<bool> {
    let replies = node.query_find_peer(hash(key)).await?;
    Ok(replies.iter().any(|reply| reply.value.is_some()))
}

#[tokio::test]
async fn a_swarm_takes_back_what_it_announced() -> TestResult {
    let runtime = UdxRuntime::new()?;
    let (nodes, config) = local_nodes(&runtime).await?;
    let (task, swarm, _connections) = spawn_swarm(config).await?;
    let key = swarm.key_pair().public_key;
    let left = [0x31; 32];
    let kept: Vec<[u8; 32]> = (0x80..0xa0).map(|byte| [byte; 32]).collect();
    for topic in kept.iter().chain([&left]) {
        swarm.join(*topic, server_only()).await?;
    }
    swarm.flush().await?;
    for topic in kept.iter().chain([&left]) {
        assert!(announced(&nodes[1], *topic, &key).await?);
    }
    assert!(reachable(&nodes[1], &key).await?);

    // Left and joined at once: it is announced in the end.
    swarm.leave(left).await?;
    swarm.join(left, server_only()).await?;
    swarm.flush().await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(announced(&nodes[1], left, &key).await?);

    swarm.leave(left).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!announced(&nodes[1], left, &key).await?);
    assert!(announced(&nodes[1], kept[0], &key).await?);
    assert!(reachable(&nodes[1], &key).await?);

    swarm.destroy().await?;
    task.await?;
    for topic in kept {
        assert!(!announced(&nodes[1], topic, &key).await?);
    }
    assert!(!reachable(&nodes[1], &key).await?);
    Ok(())
}

#[tokio::test]
async fn a_swarm_stops_soon_without_a_network() -> TestResult {
    let runtime = UdxRuntime::new()?;
    let (nodes, config) = local_nodes(&runtime).await?;
    let (task, swarm, _connections) = spawn_swarm(config).await?;
    swarm.join([0x33; 32], server_only()).await?;
    swarm.flush().await?;
    for node in &nodes {
        node.destroy().await?;
    }
    let asked = Instant::now();
    swarm.destroy().await?;
    task.await?;
    assert!(asked.elapsed() < Duration::from_millis(3_800));
    Ok(())
}

/// The two nodes that know of the key wait for it at once, and not in turn.
#[tokio::test]
async fn a_dial_of_a_key_that_is_gone_ends_soon() -> TestResult {
    let runtime = UdxRuntime::new()?;
    let (nodes, config) = local_nodes(&runtime).await?;
    let (task, swarm, _connections) = spawn_swarm(config).await?;
    let gone = swarm.key_pair().public_key;
    swarm.join([0x34; 32], server_only()).await?;
    swarm.flush().await?;
    task.abort();
    let _ = task.await;
    drop(swarm);
    let holders = nodes[0].query_find_peer(hash(&gone)).await?;
    let holders = holders.iter().filter(|reply| reply.value.is_some()).count();
    assert_eq!(holders, 2);

    let asked = Instant::now();
    let key_pair = KeyPair::generate();
    let dialled = nodes[0].connect(&key_pair, gone, &runtime).await;
    assert!(dialled.is_err());
    let waited = asked.elapsed();
    assert!(waited < Duration::from_secs(6), "{waited:?}");
    Ok(())
}
