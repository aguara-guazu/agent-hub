use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use hub_net::{
    ManagedNetwork, ModuleState, NetError, NetworkConfig, NetworkDriver, NetworkFactory,
    NetworkTopic, TopicGroups,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
type FutureResult<'a, T> = Pin<Box<dyn Future<Output = Result<T, NetError>> + Send + 'a>>;

#[derive(Default)]
struct Calls {
    starts: usize,
    stops: usize,
    reconciled: Vec<Vec<[u8; 32]>>,
}

#[derive(Clone)]
struct FakeFactory(Arc<Mutex<Calls>>);

struct FakeDriver(Arc<Mutex<Calls>>);

impl NetworkFactory for FakeFactory {
    type Driver = FakeDriver;

    fn start<'a>(&'a self, _config: NetworkConfig) -> FutureResult<'a, Self::Driver> {
        Box::pin(async move {
            self.0
                .lock()
                .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))?
                .starts += 1;
            Ok(FakeDriver(Arc::clone(&self.0)))
        })
    }
}

impl NetworkDriver for FakeDriver {
    fn reconcile<'a>(&'a mut self, topics: &'a [NetworkTopic]) -> FutureResult<'a, ()> {
        Box::pin(async move {
            self.0
                .lock()
                .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))?
                .reconciled
                .push(topics.iter().map(|topic| topic.topic).collect());
            Ok(())
        })
    }

    fn stop(self) -> FutureResult<'static, ()> {
        Box::pin(async move {
            self.0
                .lock()
                .map_err(|_| NetError::new(500, "test_lock", "lock poisoned"))?
                .stops += 1;
            Ok(())
        })
    }
}

fn topic(byte: u8) -> NetworkTopic {
    NetworkTopic {
        topic: [byte; 32],
        server: true,
        client: true,
    }
}

#[tokio::test]
async fn sharing_and_agents_toggle_one_network_without_restart() -> TestResult {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let factory = FakeFactory(Arc::clone(&calls));
    let mut network = ManagedNetwork::new(factory, NetworkConfig::default());
    let topics = TopicGroups {
        shared_projects: vec![topic(1)],
        interhub: vec![topic(2)],
    };

    network
        .apply(
            ModuleState {
                sharing: true,
                agents: false,
            },
            &topics,
        )
        .await?;
    network
        .apply(
            ModuleState {
                sharing: true,
                agents: true,
            },
            &topics,
        )
        .await?;
    network
        .apply(
            ModuleState {
                sharing: false,
                agents: true,
            },
            &topics,
        )
        .await?;
    network
        .apply(
            ModuleState {
                sharing: true,
                agents: false,
            },
            &topics,
        )
        .await?;
    network.stop().await?;

    let calls = calls
        .lock()
        .map_err(|_| std::io::Error::other("lock poisoned"))?;
    assert_eq!(calls.starts, 2);
    assert_eq!(calls.stops, 2);
    assert_eq!(
        calls.reconciled,
        vec![vec![[1; 32]], vec![[1; 32], [2; 32]], vec![[1; 32]]]
    );
    Ok(())
}
