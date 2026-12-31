//! A connect through a node that has left the network fails at once. It used to
//! try the same relays for good without ever giving the thread back, so no
//! deadline of its caller could end it.

use std::sync::mpsc;
use std::time::Duration;

use libudx::UdxRuntime;
use peeroxide_dht::hyperdht::{HyperDhtConfig, KeyPair, spawn};

#[test]
fn a_connect_through_a_node_that_left_fails() {
    let (told, ended) = mpsc::channel();
    // Apart: a thread that is never given back cannot be waited for.
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let failed = runtime.block_on(async {
            let udx = UdxRuntime::new().expect("udx");
            let mut config = HyperDhtConfig::default();
            config.dht.bootstrap = vec![];
            config.dht.port = 0;
            config.dht.host = "127.0.0.1".to_string();
            let (_, node, _events) = spawn(&udx, config).await.expect("node");
            node.destroy().await.expect("destroy");
            let relay = "127.0.0.1:9".parse().expect("address");
            let peer = KeyPair::generate().public_key;
            node.connect_to(&KeyPair::generate(), peer, relay, &udx)
                .await
                .is_err()
        });
        let _ = told.send(failed);
    });
    let failed = ended.recv_timeout(Duration::from_secs(20));
    assert_eq!(failed, Ok(true));
}
