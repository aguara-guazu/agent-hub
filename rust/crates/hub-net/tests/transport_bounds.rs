mod support;

use std::time::{Duration, Instant};

use hub_contracts::Secret;
use hub_js::JsValue;
use hub_net::{
    FrameDecoder, HubNetwork, Identity, MAX_HELLO_BYTES, MAX_PENDING_FRAMES, NetworkConfig,
    NetworkTopic, PeerSession, authenticate_connection, encode_frame, hello_now, identity,
};
use peeroxide::SwarmConnection;
use support::{
    JsonProcess, TestResult, bootstrap, build_fixture, command, number_field, text, text_field,
};

const WAIT: Duration = Duration::from_secs(120);

fn hub(seed: &str, name: &str) -> TestResult<Identity> {
    Ok(identity(Some(Secret::new(seed.repeat(10) + "AAA")), name)?)
}

fn small(index: usize) -> JsValue {
    command(vec![
        ("type", text("ih_probe")),
        ("marker", text(&index.to_string())),
    ])
}

#[test]
fn a_block_of_tiny_frames_stops_at_the_bound() -> TestResult {
    for (line, size) in [
        ("{}\n", 2_000_000),
        ("{\"type\":\"ih_acked\"}\n", 4_000_000),
    ] {
        let block = line.repeat(size / line.len());
        let started = Instant::now();
        let result = FrameDecoder::default().push_sized(block.as_bytes());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(result, Err(error) if error.code == "frame_queue_full"));
    }
    Ok(())
}

#[test]
fn a_large_frame_in_thousands_of_pieces_is_decoded_once() -> TestResult {
    let value = command(vec![("payload", text(&"x".repeat(16_000_000)))]);
    let bytes = encode_frame(&value)?;
    let mut decoder = FrameDecoder::default();
    let mut frames = Vec::new();
    let started = Instant::now();
    for piece in bytes.chunks(2_048) {
        frames.extend(decoder.push_sized(piece)?);
    }
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].bytes, bytes.len() - 1);
    assert_eq!(frames[0].value, value);
    assert_eq!(
        decoder.push_sized(b"{}\n{}")?.len() + decoder.push_sized(b"\n")?.len(),
        2
    );
    Ok(())
}

#[test]
fn a_block_holds_the_pending_bound_and_not_one_more() -> TestResult {
    let block = "{}\n".repeat(MAX_PENDING_FRAMES);
    assert_eq!(
        FrameDecoder::default().push_sized(block.as_bytes())?.len(),
        MAX_PENDING_FRAMES
    );
    let over = block + "{}\n";
    assert!(FrameDecoder::default().push_sized(over.as_bytes()).is_err());
    Ok(())
}

#[test]
fn the_largest_hello_of_1_0_x_fits_before_authentication() -> TestResult {
    let who = hub("CwsL", &"\u{1}".repeat(120))?;
    let projects = (0..1_000)
        .map(|index| format!("018f47f2-a664-7ba4-a43f-{index:012}"))
        .collect::<Vec<_>>();
    let hello = encode_frame(&hello_now(&who, &[7; 32], &projects)?)?;
    assert!(hello.len() > 39_000 && hello.len() < MAX_HELLO_BYTES);
    Ok(())
}

fn topic_of(byte: u8, server: bool) -> NetworkTopic {
    NetworkTopic {
        topic: [byte; 32],
        server,
        client: !server,
    }
}

async fn network(bootstrap: u16, topic: u8, server: bool) -> TestResult<HubNetwork> {
    let mut network = HubNetwork::start(NetworkConfig {
        bootstrap: vec![format!("127.0.0.1:{bootstrap}")],
        bind_host: "127.0.0.1".to_owned(),
        max_peers: 8,
    })
    .await?;
    network.reconcile_topics(&[topic_of(topic, server)]).await?;
    Ok(network)
}

async fn connection(
    network: &mut HubNetwork,
    topic: u8,
    server: bool,
) -> TestResult<SwarmConnection> {
    for _ in 0..18 {
        let waited = tokio::time::timeout(Duration::from_secs(5), network.next_connection()).await;
        if let Ok(connection) = waited {
            return Ok(connection.ok_or_else(|| std::io::Error::other("network stopped"))?);
        }
        network.reconcile_topics(&[]).await?;
        network.reconcile_topics(&[topic_of(topic, server)]).await?;
    }
    Err(std::io::Error::other("no connection").into())
}

/// Two Rust hubs found through one topic, each with its side of the connection.
async fn pair(
    bootstrap: u16,
    topic: u8,
) -> TestResult<(HubNetwork, SwarmConnection, HubNetwork, SwarmConnection)> {
    let mut first = network(bootstrap, topic, true).await?;
    let mut second = network(bootstrap, topic, false).await?;
    let (one, two) = tokio::join!(
        connection(&mut first, topic, true),
        connection(&mut second, topic, false)
    );
    Ok((first, one?, second, two?))
}

async fn expect_closed(session: &mut PeerSession) -> TestResult {
    let result = tokio::time::timeout(WAIT, session.next_frame()).await?;
    assert!(matches!(result, Err(error) if error.code == "frame_queue_full"));
    assert!(
        tokio::time::timeout(WAIT, session.next_frame())
            .await??
            .is_none()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_over_the_pending_bound_is_disconnected() -> TestResult {
    let fixture = build_fixture().await?;
    let (_dht, port) = bootstrap(&fixture).await?;
    let (first, one, second, two) = pair(port, 0x61).await?;
    let sender = hub("DAwM", "Sender")?;
    let receiver = hub("DQ0N", "Receiver")?;
    let (one, two) = tokio::join!(
        authenticate_connection(one, &sender, first.public_key(), &[]),
        authenticate_connection(two, &receiver, second.public_key(), &[])
    );
    let (sending, mut receiving) = (one?, two?);

    for index in 0..MAX_PENDING_FRAMES {
        sending.send(&small(index)).await?;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    for index in 0..MAX_PENDING_FRAMES {
        let frame = tokio::time::timeout(WAIT, receiving.next_frame())
            .await??
            .ok_or_else(|| std::io::Error::other("closed early"))?;
        assert_eq!(text_field(&frame.value, "marker"), Some(index.to_string()));
    }

    for index in 0..=MAX_PENDING_FRAMES {
        sending.send(&small(index)).await?;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    expect_closed(&mut receiving).await?;
    sending.close().await;
    first.shutdown().await?;
    second.shutdown().await?;
    Ok(())
}

async fn write_raw(connection: &mut SwarmConnection, bytes: &[u8]) -> TestResult {
    for chunk in bytes.chunks(1_048_576) {
        connection
            .peer
            .stream
            .write(chunk)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unauthenticated_peer_gets_one_small_frame() -> TestResult {
    let fixture = build_fixture().await?;
    let (_dht, port) = bootstrap(&fixture).await?;
    let who = hub("Dg4O", "Listener")?;

    let (first, one, second, mut raw) = pair(port, 0x62).await?;
    let started = Instant::now();
    let endless = vec![b'x'; MAX_HELLO_BYTES + 1];
    let (refused, written) = tokio::join!(
        authenticate_connection(one, &who, first.public_key(), &[]),
        write_raw(&mut raw, &endless)
    );
    written?;
    assert!(matches!(refused, Err(error) if error.code == "frame_too_large"));
    assert!(started.elapsed() < Duration::from_secs(4));
    first.shutdown().await?;
    second.shutdown().await?;

    let (first, one, second, mut raw) = pair(port, 0x63).await?;
    let other = hub("Dw8P", "Eager")?;
    let mut burst = encode_frame(&hello_now(&other, &second.public_key(), &[])?)?;
    for index in 0..2 {
        burst.extend(encode_frame(&small(index))?);
    }
    let (accepted, written) = tokio::join!(
        authenticate_connection(one, &who, first.public_key(), &[]),
        write_raw(&mut raw, &burst)
    );
    written?;
    let mut session = accepted?;
    for index in 0..2 {
        let frame = tokio::time::timeout(WAIT, session.next_frame())
            .await??
            .ok_or_else(|| std::io::Error::other("closed early"))?;
        assert_eq!(text_field(&frame.value, "marker"), Some(index.to_string()));
    }
    session.close().await;
    first.shutdown().await?;
    second.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_frames_before_an_invalid_line_are_handed_out_before_closing() -> TestResult {
    let fixture = build_fixture().await?;
    let (_dht, port) = bootstrap(&fixture).await?;
    let (first, one, second, mut raw) = pair(port, 0x65).await?;
    let who = hub("Dg4O", "Listener")?;
    let other = hub("Dw8P", "Garbled")?;
    let mut burst = encode_frame(&hello_now(&other, &second.public_key(), &[])?)?;
    burst.extend(encode_frame(&small(0))?);
    burst.extend_from_slice(b"{\n");
    burst.extend(encode_frame(&small(1))?);
    let (accepted, written) = tokio::join!(
        authenticate_connection(one, &who, first.public_key(), &[]),
        write_raw(&mut raw, &burst)
    );
    written?;
    let mut session = accepted?;
    let frame = tokio::time::timeout(WAIT, session.next_frame())
        .await??
        .ok_or_else(|| std::io::Error::other("closed early"))?;
    assert_eq!(text_field(&frame.value, "marker"), Some("0".to_owned()));
    assert!(!session.closed());
    let after = tokio::time::timeout(WAIT, session.next_frame()).await?;
    assert!(matches!(after, Err(error) if error.code == "frame_invalid"));
    assert!(session.closed());
    session.close().await;
    first.shutdown().await?;
    second.shutdown().await?;
    Ok(())
}

/// A peer that stops acknowledging does not keep its stream past the `hello` deadline.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_peer_releases_its_stream_at_the_hello_deadline() -> TestResult {
    let fixture = build_fixture().await?;
    let (_dht, port) = bootstrap(&fixture).await?;
    let mut node = {
        let mut process = tokio::process::Command::new("node");
        process
            .arg(fixture.path("node/mute.mjs"))
            .arg(port.to_string())
            .arg(hex::encode([0x66; 32]));
        JsonProcess::spawn(process).await?
    };
    let ready = node.event("ready").await?;
    let pid = number_field(&ready, "pid").ok_or_else(|| std::io::Error::other("no pid"))?;
    let mut running = network(port, 0x66, false).await?;
    let found = connection(&mut running, 0x66, false).await?;
    node.event("connected").await?;
    let stream = found.peer.stream.get_ref().handle();
    let stopped = std::process::Command::new("kill")
        .args(["-STOP", &(pid as u32).to_string()])
        .status()?;
    assert!(stopped.success());

    let who = hub("Dg4O", "Listener")?;
    let refused = authenticate_connection(found, &who, running.public_key(), &[]).await;
    assert!(matches!(refused, Err(error) if error.code == "hello_timeout"));
    tokio::time::timeout(Duration::from_secs(1), stream.released()).await?;
    node.kill().await;
    running.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_pages_cross_between_rust_and_a_real_1_0_x_hub() -> TestResult {
    const PAGES: usize = 4;
    const SIZE: usize = 8_000_000;
    let fixture = build_fixture().await?;
    let (_dht, port) = bootstrap(&fixture).await?;
    let mut node = {
        let mut process = tokio::process::Command::new("node");
        process
            .arg(fixture.path("node/real-hub.mjs"))
            .arg(port.to_string())
            .arg(hex::encode([0x64; 32]))
            .args(["1", "0", "node-pages"]);
        JsonProcess::spawn(process).await?
    };
    node.event("ready").await?;
    let mut running = network(port, 0x64, false).await?;
    let found = connection(&mut running, 0x64, false).await?;
    let who = hub("EBAQ", "Rust pages")?;
    let mut session = authenticate_connection(found, &who, running.public_key(), &[]).await?;
    node.event("connected").await?;

    let asked = node
        .send(command(vec![
            ("cmd", text("send_bulk")),
            ("count", JsValue::Number(PAGES as f64)),
            ("size", JsValue::Number(SIZE as f64)),
        ]))
        .await?;
    let payload = "y".repeat(SIZE);
    let pages = async {
        for index in 0..PAGES {
            session
                .send(&command(vec![
                    ("type", text("ih_bulk")),
                    ("marker", text(&format!("rust-{index}"))),
                    ("payload", text(&payload)),
                ]))
                .await?;
        }
        TestResult::Ok(())
    };
    tokio::time::timeout(WAIT, pages).await??;
    node.reply(asked).await?;
    for index in 0..PAGES {
        let received = node.frame(&format!("rust-{index}")).await?;
        assert!(number_field(&received, "bytes").is_some_and(|bytes| bytes > SIZE as f64));
    }
    let mut pages = 0;
    while pages < PAGES {
        let frame = tokio::time::timeout(WAIT, session.next_frame())
            .await??
            .ok_or_else(|| std::io::Error::other("closed early"))?;
        if text_field(&frame.value, "type").as_deref() == Some("ih_bulk") {
            assert_eq!(text_field(&frame.value, "marker"), Some(pages.to_string()));
            assert!(frame.bytes > SIZE);
            pages += 1;
        }
    }
    assert!(!session.closed());
    session.close().await;
    running.shutdown().await?;
    node.kill().await;
    Ok(())
}
