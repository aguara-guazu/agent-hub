//! When a connection that was lost soon after it was made is dialled again, as
//! Hyperswarm does it.

use std::time::Duration;

use peeroxide::{JoinOpts, SwarmConfig, SwarmConnection, spawn as spawn_swarm};
use peeroxide_dht::hyperdht::{HyperDhtConfig, spawn};
use peeroxide_dht::rpc::DhtConfig;
use tokio::sync::mpsc::Receiver;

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

async fn next(conns: &mut Receiver<SwarmConnection>, within: Duration) -> Option<SwarmConnection> {
    tokio::time::timeout(within, conns.recv())
        .await
        .ok()
        .flatten()
}

#[tokio::test]
async fn a_lost_connection_is_dialled_again_as_in_hyperswarm() {
    tokio::time::timeout(Duration::from_secs(120), run())
        .await
        .expect("timed out")
        .expect("failed");
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let rt = libudx::UdxRuntime::new()?;
    let (_, bs, _) = spawn(&rt, local_dht(vec![])).await?;
    let bootstrap = vec![format!("127.0.0.1:{}", bs.local_port().await?)];
    let mut nodes = Vec::new();
    for _ in 0..2 {
        let (_, node, _) = spawn(&rt, local_dht(bootstrap.clone())).await?;
        node.bootstrapped().await?;
        nodes.push(node);
    }
    let topic = [0x92; 32];
    let mut server_only = JoinOpts::default();
    server_only.client = false;
    let client_only = || {
        let mut opts = JoinOpts::default();
        opts.server = false;
        opts
    };

    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap.clone());
    let (_, server, mut accepted) = spawn_swarm(config).await?;
    server.join(topic, server_only).await?;
    server.flush().await?;

    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap.clone());
    let (_, client, mut conns) = spawn_swarm(config).await?;
    client.join(topic, client_only()).await?;

    let ten = Duration::from_secs(10);
    let conn = next(&mut conns, ten).await.ok_or("not connected")?;
    drop((conn, next(&mut accepted, ten).await.ok_or("not accepted")?));

    // A peer reached once is proven: after one loss it waits about a second.
    let conn = next(&mut conns, Duration::from_secs(3))
        .await
        .ok_or("not dialled again within 3 s of the first loss")?;
    drop((conn, next(&mut accepted, ten).await.ok_or("not accepted")?));

    // After the second it waits about five, and the lookup made because the
    // connection was lost does not cut that short.
    assert!(
        next(&mut conns, Duration::from_secs(1)).await.is_none(),
        "dialled with no wait after the second loss"
    );
    // A topic joined again finds the peer, which is dialled at once.
    client.leave(topic).await?;
    client.join(topic, client_only()).await?;
    let conn = next(&mut conns, Duration::from_millis(2500))
        .await
        .ok_or("a waiting peer found again was not dialled")?;
    // The wait it was found in no longer runs: this loss starts its own.
    drop((conn, next(&mut accepted, ten).await.ok_or("not accepted")?));
    next(&mut conns, Duration::from_secs(3))
        .await
        .ok_or("the wait the peer was found in was still running")?;

    client.destroy().await?;
    server.destroy().await?;
    for node in &nodes {
        node.destroy().await?;
    }
    bs.destroy().await?;
    Ok(())
}
