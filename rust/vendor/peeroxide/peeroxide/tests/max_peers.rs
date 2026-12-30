//! A swarm never holds more connections than `max_peers`, however many
//! peers it dials at once, so that a `memory_budget` shared out over
//! `max_peers` holds.

use std::time::Duration;

use peeroxide::{JoinOpts, SwarmConfig, spawn as spawn_swarm};
use peeroxide_dht::hyperdht::{HyperDhtConfig, spawn};
use peeroxide_dht::rpc::DhtConfig;

fn local_dht(bootstrap: Vec<String>, firewalled: bool) -> HyperDhtConfig {
    let mut dht = DhtConfig::default();
    dht.bootstrap = bootstrap;
    dht.port = 0;
    dht.host = "127.0.0.1".to_string();
    dht.firewalled = firewalled;
    if !firewalled {
        dht.ephemeral = Some(false);
    }
    let mut config = HyperDhtConfig::default();
    config.dht = dht;
    config
}

#[tokio::test]
async fn a_swarm_that_dials_several_peers_at_once_keeps_to_max_peers() {
    let _ = tracing_subscriber::fmt::try_init();
    tokio::time::timeout(Duration::from_secs(120), run())
        .await
        .expect("timed out")
        .expect("failed");
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let rt = libudx::UdxRuntime::new()?;
    // Reachable DHT nodes, which store announces and relay handshakes.
    let (_bs_join, bs, _bs_rx) = spawn(&rt, local_dht(vec![], false)).await?;
    let bootstrap = vec![format!("127.0.0.1:{}", bs.local_port().await?)];
    let mut nodes = Vec::new();
    for _ in 0..3 {
        let (_, node, _) = spawn(&rt, local_dht(bootstrap.clone(), false)).await?;
        node.bootstrapped().await?;
        nodes.push(node);
    }
    let topic = [0x6d; 32];

    // Three servers on the topic.
    let mut servers = Vec::new();
    for _ in 0..3 {
        let mut config = SwarmConfig::default();
        config.dht = local_dht(bootstrap.clone(), false);
        let (task, server, conn_rx) = spawn_swarm(config).await?;
        let mut opts = JoinOpts::default();
        opts.client = false;
        server.join(topic, opts).await?;
        server.flush().await?;
        servers.push((task, server, conn_rx));
    }

    // A client with room for one peer, which dials up to three at once.
    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap, false);
    config.max_peers = 1;
    assert!(config.max_parallel >= 3);
    let (_task, client, mut conn_rx) = spawn_swarm(config).await?;
    let mut opts = JoinOpts::default();
    opts.server = false;
    client.join(topic, opts).await?;
    client.flush().await?;

    // The first connection, and then none for as long as it is held.
    let mut connections = Vec::new();
    let first = tokio::time::timeout(Duration::from_secs(30), conn_rx.recv())
        .await
        .map_err(|_| "no connection")?
        .ok_or("connection channel closed")?;
    connections.push(first);
    let quiet = tokio::time::Instant::now() + Duration::from_secs(15);
    while let Ok(Some(conn)) = tokio::time::timeout_at(quiet, conn_rx.recv()).await {
        connections.push(conn);
    }
    assert_eq!(
        connections.len(),
        1,
        "a swarm with max_peers = 1 held {} connections",
        connections.len()
    );

    client.destroy().await?;
    for (_, server, _) in &servers {
        server.destroy().await?;
    }
    for node in &nodes {
        node.destroy().await?;
    }
    bs.destroy().await?;
    Ok(())
}

#[tokio::test]
async fn a_dropped_connection_frees_its_slot_for_the_same_peer() {
    let _ = tracing_subscriber::fmt::try_init();
    tokio::time::timeout(Duration::from_secs(120), reconnect())
        .await
        .expect("timed out")
        .expect("failed");
}

async fn reconnect() -> Result<(), Box<dyn std::error::Error>> {
    let rt = libudx::UdxRuntime::new()?;
    let (_bs_join, bs, _bs_rx) = spawn(&rt, local_dht(vec![], false)).await?;
    let bootstrap = vec![format!("127.0.0.1:{}", bs.local_port().await?)];
    let mut nodes = Vec::new();
    for _ in 0..3 {
        let (_, node, _) = spawn(&rt, local_dht(bootstrap.clone(), false)).await?;
        node.bootstrapped().await?;
        nodes.push(node);
    }
    let topic = [0x72; 32];

    // A server with room for one peer.
    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap.clone(), false);
    config.max_peers = 1;
    let (_server_task, server, mut server_rx) = spawn_swarm(config).await?;
    let mut opts = JoinOpts::default();
    opts.client = false;
    server.join(topic, opts).await?;
    server.flush().await?;

    let key_pair = peeroxide::KeyPair::generate();
    for round in 0..2 {
        let mut config = SwarmConfig::default();
        config.dht = local_dht(bootstrap.clone(), false);
        config.key_pair = Some(key_pair.clone());
        let (_task, client, mut client_rx) = spawn_swarm(config).await?;
        let mut opts = JoinOpts::default();
        opts.server = false;
        client.join(topic, opts).await?;

        let accepted = tokio::time::timeout(Duration::from_secs(30), server_rx.recv())
            .await
            .map_err(|_| format!("round {round}: the server accepted no connection"))?
            .ok_or("connection channel closed")?;
        assert_eq!(accepted.remote_public_key(), &key_pair.public_key);
        let dialed = tokio::time::timeout(Duration::from_secs(30), client_rx.recv())
            .await
            .map_err(|_| format!("round {round}: the client made no connection"))?
            .ok_or("connection channel closed")?;

        // Close the connection at both ends; the server's slot is free again.
        drop(accepted);
        drop(dialed);
        client.destroy().await?;
    }

    server.destroy().await?;
    for node in &nodes {
        node.destroy().await?;
    }
    bs.destroy().await?;
    Ok(())
}

#[tokio::test]
async fn a_handshake_whose_stream_never_comes_up_gives_its_slot_back() {
    let _ = tracing_subscriber::fmt::try_init();
    tokio::time::timeout(Duration::from_secs(90), stalled_handshake())
        .await
        .expect("timed out")
        .expect("failed");
}

/// A client completes a handshake with a server that has room for one peer,
/// then never sends the stream its first packet. The handshake says it came
/// through a relay, so the server listens for that packet rather than dialling
/// back, and its stream, sending nothing, never gives up on its own. The
/// server must give the slot back within its setup deadline (20 s).
async fn stalled_handshake() -> Result<(), Box<dyn std::error::Error>> {
    use peeroxide_dht::Router;
    use peeroxide_dht::crypto::hash;
    use peeroxide_dht::hyperdht::KeyPair;
    use peeroxide_dht::hyperdht_messages::{
        FIREWALL_UNKNOWN, NoisePayload, PEER_HANDSHAKE, UdxInfo,
    };
    use peeroxide_dht::messages::Ipv4Peer;
    use peeroxide_dht::noise::Keypair as NoiseKeypair;
    use peeroxide_dht::noise_wrap::NoiseWrap;
    use peeroxide_dht::rpc::UserRequestParams;

    let rt = libudx::UdxRuntime::new()?;
    let (_bs_join, bs, _bs_rx) = spawn(&rt, local_dht(vec![], false)).await?;
    let bootstrap = vec![format!("127.0.0.1:{}", bs.local_port().await?)];

    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap.clone(), false);
    config.max_peers = 1;
    let (_server_task, server, mut server_rx) = spawn_swarm(config).await?;
    let mut opts = JoinOpts::default();
    opts.client = false;
    server.join([0x73; 32], opts).await?;
    let server_pk = server.key_pair().public_key;
    let server_port = server.dht().local_port().await?;

    let (_client_join, client, _client_rx) = spawn(&rt, local_dht(bootstrap, false)).await?;
    client.bootstrapped().await?;

    // The stalled client: a handshake straight to the server, which takes the
    // slot and waits for a stream that is never opened.
    let stalled = KeyPair::generate();
    let mut nw = NoiseWrap::new_initiator(
        NoiseKeypair {
            public_key: stalled.public_key,
            secret_key: stalled.secret_key,
        },
        server_pk,
    );
    let noise = nw.send(&NoisePayload {
        version: 1,
        error: 0,
        firewall: FIREWALL_UNKNOWN,
        holepunch: None,
        addresses4: vec![],
        addresses6: vec![],
        udx: Some(UdxInfo {
            version: 1,
            reusable_socket: false,
            id: 1,
            seq: 0,
        }),
        secret_stream: None,
        relay_through: None,
        relay_addresses: None,
    })?;
    let mut params = UserRequestParams::default();
    params.command = PEER_HANDSHAKE;
    params.target = Some(hash(&server_pk));
    let client_address = Ipv4Peer {
        host: "127.0.0.1".to_string(),
        port: client.local_port().await?,
    };
    params.value = Some(Router::encode_client_handshake(
        noise,
        Some(client_address),
        None,
    )?);
    let resp = client
        .dht()
        .request(params, "127.0.0.1", server_port)
        .await?;
    assert_eq!(resp.error, 0);
    assert!(
        resp.value.is_some(),
        "the server did not answer the handshake"
    );
    let stalled_at = tokio::time::Instant::now();

    // A real peer, retrying until the slot is free.
    let server_addr = format!("127.0.0.1:{server_port}").parse()?;
    let peer = KeyPair::generate();
    let _conn = loop {
        let attempt = tokio::time::timeout(
            Duration::from_secs(5),
            client.connect_to(&peer, server_pk, server_addr, &rt),
        );
        if let Ok(Ok(conn)) = attempt.await {
            break conn;
        }
        if stalled_at.elapsed() > Duration::from_secs(45) {
            return Err("the stalled handshake still holds the server's only slot".into());
        }
    };
    let accepted = tokio::time::timeout(Duration::from_secs(10), server_rx.recv())
        .await
        .map_err(|_| "the server delivered no connection")?
        .ok_or("connection channel closed")?;
    assert_eq!(accepted.remote_public_key(), &peer.public_key);

    server.destroy().await?;
    client.destroy().await?;
    bs.destroy().await?;
    Ok(())
}

/// A server swarm with room for one peer, and a DHT node to dial it from.
struct OneSlotServer {
    rt: libudx::UdxRuntime,
    bs: peeroxide_dht::hyperdht::HyperDhtHandle,
    server: peeroxide::SwarmHandle,
    accepted: tokio::sync::mpsc::Receiver<peeroxide::SwarmConnection>,
    client: peeroxide_dht::hyperdht::HyperDhtHandle,
    server_pk: [u8; 32],
    server_addr: std::net::SocketAddr,
}

impl OneSlotServer {
    async fn start(topic: [u8; 32]) -> Result<Self, Box<dyn std::error::Error>> {
        let rt = libudx::UdxRuntime::new()?;
        let (_, bs, _) = spawn(&rt, local_dht(vec![], false)).await?;
        let bootstrap = vec![format!("127.0.0.1:{}", bs.local_port().await?)];
        let mut config = SwarmConfig::default();
        config.dht = local_dht(bootstrap.clone(), false);
        config.max_peers = 1;
        let (_, server, accepted) = spawn_swarm(config).await?;
        let mut opts = JoinOpts::default();
        opts.client = false;
        server.join(topic, opts).await?;
        let server_pk = server.key_pair().public_key;
        let server_addr = format!("127.0.0.1:{}", server.dht().local_port().await?).parse()?;
        let (_, client, _) = spawn(&rt, local_dht(bootstrap, false)).await?;
        client.bootstrapped().await?;
        Ok(Self {
            rt,
            bs,
            server,
            accepted,
            client,
            server_pk,
            server_addr,
        })
    }

    /// Dial the server as `peer`, giving up after `within`.
    async fn dial(
        &self,
        peer: &peeroxide_dht::hyperdht::KeyPair,
        within: Duration,
    ) -> Option<peeroxide_dht::hyperdht::PeerConnection> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let attempt = self
                .client
                .connect_to(peer, self.server_pk, self.server_addr, &self.rt);
            if let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_secs(3), attempt).await {
                return Some(conn);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
        }
    }

    async fn accept(&mut self) -> Result<peeroxide::SwarmConnection, Box<dyn std::error::Error>> {
        Ok(
            tokio::time::timeout(Duration::from_secs(10), self.accepted.recv())
                .await
                .map_err(|_| "the server delivered no connection")?
                .ok_or("connection channel closed")?,
        )
    }

    async fn destroy(self) -> Result<(), Box<dyn std::error::Error>> {
        self.server.destroy().await?;
        self.client.destroy().await?;
        self.bs.destroy().await?;
        Ok(())
    }
}

#[tokio::test]
async fn a_stream_kept_apart_from_its_connection_keeps_its_slot() {
    let _ = tracing_subscriber::fmt::try_init();
    tokio::time::timeout(Duration::from_secs(90), stream_kept_apart())
        .await
        .expect("timed out")
        .expect("failed");
}

async fn stream_kept_apart() -> Result<(), Box<dyn std::error::Error>> {
    use peeroxide_dht::hyperdht::KeyPair;
    let mut net = OneSlotServer::start([0x74; 32]).await?;
    let _first = net
        .dial(&KeyPair::generate(), Duration::from_secs(10))
        .await
        .ok_or("first dial failed")?;

    // Only the stream is kept; the rest of the connection is dropped.
    let stream = {
        let accepted = net.accept().await?;
        accepted.peer.stream
    };
    assert!(
        net.dial(&KeyPair::generate(), Duration::from_secs(5))
            .await
            .is_none(),
        "a second peer took the slot of a stream still in use"
    );

    drop(stream);
    net.dial(&KeyPair::generate(), Duration::from_secs(20))
        .await
        .ok_or("the slot was not freed when the stream was dropped")?;
    net.destroy().await
}

#[tokio::test]
async fn a_connection_closed_by_its_remote_frees_its_slot() {
    let _ = tracing_subscriber::fmt::try_init();
    tokio::time::timeout(Duration::from_secs(90), closed_by_remote())
        .await
        .expect("timed out")
        .expect("failed");
}

async fn closed_by_remote() -> Result<(), Box<dyn std::error::Error>> {
    use peeroxide_dht::hyperdht::KeyPair;
    let mut net = OneSlotServer::start([0x75; 32]).await?;
    let first = net
        .dial(&KeyPair::generate(), Duration::from_secs(10))
        .await
        .ok_or("first dial failed")?;
    // The application holds on to its connection.
    let _held = net.accept().await?;

    first.stream.get_ref().handle().destroy();
    net.dial(&KeyPair::generate(), Duration::from_secs(20))
        .await
        .ok_or("the slot of a connection its remote closed was not freed")?;
    net.destroy().await
}

#[tokio::test]
async fn a_closed_connection_keeps_its_slot_until_what_it_sent_is_read() {
    let _ = tracing_subscriber::fmt::try_init();
    tokio::time::timeout(Duration::from_secs(90), closed_with_data())
        .await
        .expect("timed out")
        .expect("failed");
}

async fn closed_with_data() -> Result<(), Box<dyn std::error::Error>> {
    use peeroxide_dht::hyperdht::KeyPair;
    let mut net = OneSlotServer::start([0x76; 32]).await?;
    let mut first = net
        .dial(&KeyPair::generate(), Duration::from_secs(10))
        .await
        .ok_or("first dial failed")?;
    let mut held = net.accept().await?;

    first.stream.write(b"read me").await?;
    // Delivered and acknowledged before the stream is destroyed.
    first.stream.shutdown().await?;
    first.stream.get_ref().handle().destroy();
    assert!(
        net.dial(&KeyPair::generate(), Duration::from_secs(5))
            .await
            .is_none(),
        "the slot was freed with data the application has not read"
    );

    assert_eq!(
        held.peer.stream.read().await?.as_deref(),
        Some(&b"read me"[..])
    );
    assert_eq!(held.peer.stream.read().await?, None);
    net.dial(&KeyPair::generate(), Duration::from_secs(20))
        .await
        .ok_or("the slot was not freed once what arrived was read")?;
    net.destroy().await
}

#[tokio::test]
async fn handshakes_never_finished_do_not_keep_others_out() {
    let _ = tracing_subscriber::fmt::try_init();
    tokio::time::timeout(Duration::from_secs(90), unfinished_handshakes())
        .await
        .expect("timed out")
        .expect("failed");
}

/// A handshake the server answers and then waits on: it says it came through a
/// relay, so the server listens for a first packet that never comes.
fn unfinished_handshake(
    server_pk: [u8; 32],
    client_port: u16,
    index: usize,
) -> Result<peeroxide_dht::rpc::UserRequestParams, Box<dyn std::error::Error + Send + Sync>> {
    use peeroxide_dht::Router;
    use peeroxide_dht::crypto::hash;
    use peeroxide_dht::hyperdht::KeyPair;
    use peeroxide_dht::hyperdht_messages::{
        FIREWALL_UNKNOWN, NoisePayload, PEER_HANDSHAKE, UdxInfo,
    };
    use peeroxide_dht::messages::Ipv4Peer;
    use peeroxide_dht::noise::Keypair as NoiseKeypair;
    use peeroxide_dht::noise_wrap::NoiseWrap;
    use peeroxide_dht::rpc::UserRequestParams;

    let stalled = KeyPair::generate();
    let mut nw = NoiseWrap::new_initiator(
        NoiseKeypair {
            public_key: stalled.public_key,
            secret_key: stalled.secret_key,
        },
        server_pk,
    );
    let noise = nw.send(&NoisePayload {
        version: 1,
        error: 0,
        firewall: FIREWALL_UNKNOWN,
        holepunch: None,
        addresses4: vec![],
        addresses6: vec![],
        udx: Some(UdxInfo {
            version: 1,
            reusable_socket: false,
            id: index as u64 + 1,
            seq: 0,
        }),
        secret_stream: None,
        relay_through: None,
        relay_addresses: None,
    })?;
    let mut params = UserRequestParams::default();
    params.command = PEER_HANDSHAKE;
    params.target = Some(hash(&server_pk));
    let client_address = Ipv4Peer {
        host: "127.0.0.1".to_string(),
        port: client_port,
    };
    params.value = Some(Router::encode_client_handshake(
        noise,
        Some(client_address),
        None,
    )?);
    Ok(params)
}

/// Start `count` unfinished handshakes, one after another.
async fn start_unfinished(
    client: &peeroxide_dht::hyperdht::HyperDhtHandle,
    server_pk: [u8; 32],
    server_port: u16,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    for index in 0..count {
        let params = unfinished_handshake(server_pk, client.local_port().await?, index)
            .map_err(|error| error.to_string())?;
        let resp = client
            .dht()
            .request(params, "127.0.0.1", server_port)
            .await?;
        if resp.value.is_none() {
            return Err(format!("handshake {index} was not answered").into());
        }
    }
    Ok(())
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_peer_gets_in_while_handshakes_keep_arriving() {
    let _ = tracing_subscriber::fmt::try_init();
    tokio::time::timeout(Duration::from_secs(90), slow_peers_under_load())
        .await
        .expect("timed out")
        .expect("failed");
}

/// Peers with 200 ms and 400 ms round trips connect while another remote starts
/// 400 handshakes a second and finishes none.
async fn slow_peers_under_load() -> Result<(), Box<dyn std::error::Error>> {
    use peeroxide_dht::hyperdht::KeyPair;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let rt = libudx::UdxRuntime::new()?;
    let (_bs_join, bs, _bs_rx) = spawn(&rt, local_dht(vec![], false)).await?;
    let bootstrap = vec![format!("127.0.0.1:{}", bs.local_port().await?)];

    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap.clone(), false);
    config.max_peers = 32;
    let (_server_task, server, mut server_rx) = spawn_swarm(config).await?;
    let mut opts = JoinOpts::default();
    opts.client = false;
    server.join([0x79; 32], opts).await?;
    let server_pk = server.key_pair().public_key;
    let server_port = server.dht().local_port().await?;

    let (_flood_join, flooder, _flood_rx) = spawn(&rt, local_dht(bootstrap.clone(), false)).await?;
    flooder.bootstrapped().await?;
    let flooder = Arc::new(flooder);
    let flooder_port = flooder.local_port().await?;
    let answered = Arc::new(AtomicUsize::new(0));
    let flood = tokio::spawn({
        let (flooder, answered) = (flooder.clone(), answered.clone());
        async move {
            let mut pace = tokio::time::interval(Duration::from_micros(2_500));
            for index in 0.. {
                pace.tick().await;
                let Ok(params) = unfinished_handshake(server_pk, flooder_port, index) else {
                    return;
                };
                let (flooder, answered) = (flooder.clone(), answered.clone());
                tokio::spawn(async move {
                    let reply = flooder
                        .dht()
                        .request(params, "127.0.0.1", server_port)
                        .await;
                    if reply.is_ok_and(|reply| reply.value.is_some()) {
                        answered.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        }
    });
    let began = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(1)).await;

    for round_trip in [200, 400, 200, 400] {
        let (path, relay) = delayed_path(server_port, Duration::from_millis(round_trip)).await?;
        let (_client_join, client, _client_rx) =
            spawn(&rt, local_dht(bootstrap.clone(), false)).await?;
        client.bootstrapped().await?;
        let peer = KeyPair::generate();
        let _conn = tokio::time::timeout(
            Duration::from_secs(8),
            client.connect_to(&peer, server_pk, path, &rt),
        )
        .await
        .map_err(|_| format!("the {round_trip} ms peer could not connect"))??;
        let accepted = tokio::time::timeout(Duration::from_secs(8), server_rx.recv())
            .await
            .map_err(|_| format!("the server delivered no {round_trip} ms connection"))?
            .ok_or("connection channel closed")?;
        assert_eq!(accepted.remote_public_key(), &peer.public_key);
        client.destroy().await?;
        relay.abort();
    }

    let rate = answered.load(Ordering::Relaxed) as f64 / began.elapsed().as_secs_f64();
    assert!(
        rate > 340.0,
        "only {rate:.0} handshakes a second were answered"
    );
    flood.abort();

    server.destroy().await?;
    flooder.dht().destroy().await?;
    bs.destroy().await?;
    Ok(())
}

/// More handshakes than the server has slots or tracks are left unfinished.
/// A peer that completes its own still gets in at once, and the server's own
/// dials are not held up.
async fn unfinished_handshakes() -> Result<(), Box<dyn std::error::Error>> {
    use peeroxide_dht::hyperdht::KeyPair;
    let rt = libudx::UdxRuntime::new()?;
    let (_bs_join, bs, _bs_rx) = spawn(&rt, local_dht(vec![], false)).await?;
    let bootstrap = vec![format!("127.0.0.1:{}", bs.local_port().await?)];

    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap.clone(), false);
    config.max_peers = 32;
    let (_server_task, server, mut server_rx) = spawn_swarm(config).await?;
    let mut opts = JoinOpts::default();
    opts.client = false;
    server.join([0x77; 32], opts).await?;
    let server_pk = server.key_pair().public_key;
    let server_port = server.dht().local_port().await?;

    // A swarm the server dials by key while the handshakes are pending.
    let mut config = SwarmConfig::default();
    config.dht = local_dht(bootstrap.clone(), false);
    let (_other_task, other, mut other_rx) = spawn_swarm(config).await?;
    let mut opts = JoinOpts::default();
    opts.client = false;
    other.join([0x78; 32], opts).await?;
    other.flush().await?;

    let (_client_join, client, _client_rx) = spawn(&rt, local_dht(bootstrap, false)).await?;
    client.bootstrapped().await?;
    start_unfinished(&client, server_pk, server_port, 78).await?;

    let server_addr = format!("127.0.0.1:{server_port}").parse()?;
    let peer = KeyPair::generate();
    let _conn = tokio::time::timeout(
        Duration::from_secs(3),
        client.connect_to(&peer, server_pk, server_addr, &rt),
    )
    .await
    .map_err(|_| "a new peer could not connect")??;
    let accepted = tokio::time::timeout(Duration::from_secs(3), server_rx.recv())
        .await
        .map_err(|_| "the server delivered no connection")?
        .ok_or("connection channel closed")?;
    assert_eq!(accepted.remote_public_key(), &peer.public_key);

    server.join_peer(other.key_pair().public_key).await?;
    let dialed = tokio::time::timeout(Duration::from_secs(10), server_rx.recv())
        .await
        .map_err(|_| "the server's own dial was held up")?
        .ok_or("connection channel closed")?;
    assert_eq!(dialed.remote_public_key(), &other.key_pair().public_key);
    let _other_side = tokio::time::timeout(Duration::from_secs(10), other_rx.recv())
        .await
        .map_err(|_| "the dialed swarm delivered no connection")?;

    server.destroy().await?;
    other.destroy().await?;
    client.destroy().await?;
    bs.destroy().await?;
    Ok(())
}
