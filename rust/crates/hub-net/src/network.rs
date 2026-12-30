use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use peeroxide::{JoinOpts, SwarmConfig, SwarmConnection, SwarmHandle, spawn};
use peeroxide_dht::hyperdht::HyperDhtConfig;
use peeroxide_dht::rpc::DhtConfig;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::NetError;

pub type NetFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, NetError>> + Send + 'a>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkConfig {
    pub bootstrap: Vec<String>,
    pub bind_host: String,
    pub max_peers: usize,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bootstrap: Vec::new(),
            bind_host: "0.0.0.0".to_owned(),
            max_peers: 32,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkTopic {
    pub topic: [u8; 32],
    pub server: bool,
    pub client: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TopicGroups {
    pub shared_projects: Vec<NetworkTopic>,
    pub interhub: Vec<NetworkTopic>,
}

/// Module switches as the network receives them. `sharing` is the effective state,
/// with its Memory requirement resolved. `agents` gates inter-hub routes and tools
/// above this crate, not topic membership.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModuleState {
    pub sharing: bool,
    pub agents: bool,
}

pub trait NetworkDriver: Send {
    fn reconcile<'a>(&'a mut self, topics: &'a [NetworkTopic]) -> NetFuture<'a, ()>;
    fn stop(self) -> NetFuture<'static, ()>
    where
        Self: Sized + 'static;
}

pub trait NetworkFactory: Send + Sync {
    type Driver: NetworkDriver + 'static;

    fn start<'a>(&'a self, config: NetworkConfig) -> NetFuture<'a, Self::Driver>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PeeroxideFactory;

impl NetworkFactory for PeeroxideFactory {
    type Driver = HubNetwork;

    fn start<'a>(&'a self, config: NetworkConfig) -> NetFuture<'a, Self::Driver> {
        Box::pin(HubNetwork::start(config))
    }
}

pub struct ManagedNetwork<F: NetworkFactory> {
    factory: F,
    config: NetworkConfig,
    driver: Option<F::Driver>,
}

impl<F: NetworkFactory> ManagedNetwork<F> {
    pub fn new(factory: F, config: NetworkConfig) -> Self {
        Self {
            factory,
            config,
            driver: None,
        }
    }

    pub fn running(&self) -> bool {
        self.driver.is_some()
    }

    pub async fn apply(
        &mut self,
        modules: ModuleState,
        groups: &TopicGroups,
    ) -> Result<(), NetError> {
        let topics = desired_topics(modules, groups);
        if topics.is_empty() {
            if let Some(driver) = self.driver.take() {
                driver.stop().await?;
            }
            return Ok(());
        }
        if self.driver.is_none() {
            self.driver = Some(self.factory.start(self.config.clone()).await?);
        }
        if let Some(driver) = &mut self.driver {
            driver.reconcile(&topics).await?;
        }
        Ok(())
    }

    pub async fn stop(mut self) -> Result<(), NetError> {
        if let Some(driver) = self.driver.take() {
            driver.stop().await?;
        }
        Ok(())
    }

    pub fn driver_mut(&mut self) -> Option<&mut F::Driver> {
        self.driver.as_mut()
    }
}

fn desired_topics(modules: ModuleState, groups: &TopicGroups) -> Vec<NetworkTopic> {
    if !modules.sharing {
        return Vec::new();
    }
    let mut wanted = Vec::<NetworkTopic>::new();
    for topic in groups.shared_projects.iter().chain(&groups.interhub) {
        if let Some(existing) = wanted.iter_mut().find(|entry| entry.topic == topic.topic) {
            existing.server |= topic.server;
            existing.client |= topic.client;
        } else {
            wanted.push(topic.clone());
        }
    }
    wanted
}

pub struct HubNetwork {
    handle: SwarmHandle,
    connections: mpsc::Receiver<SwarmConnection>,
    task: JoinHandle<()>,
    joined: HashMap<[u8; 32], (bool, bool)>,
}

impl HubNetwork {
    pub async fn start(config: NetworkConfig) -> Result<Self, NetError> {
        let mut dht = DhtConfig::default();
        dht.bootstrap = config.bootstrap;
        dht.host = config.bind_host;
        let mut hyper = HyperDhtConfig::default();
        hyper.dht = dht;
        let mut swarm = SwarmConfig::default();
        swarm.dht = hyper;
        swarm.max_peers = config.max_peers;
        let (task, handle, connections) = spawn(swarm)
            .await
            .map_err(|error| NetError::new(503, "network_unavailable", error.to_string()))?;
        Ok(Self {
            handle,
            connections,
            task,
            joined: HashMap::new(),
        })
    }

    pub async fn reconcile_topics(&mut self, topics: &[NetworkTopic]) -> Result<(), NetError> {
        let wanted = topics
            .iter()
            .map(|topic| (topic.topic, (topic.server, topic.client)))
            .collect::<HashMap<_, _>>();
        let stale = self
            .joined
            .iter()
            .filter_map(|(topic, mode)| (wanted.get(topic) != Some(mode)).then_some(*topic))
            .collect::<Vec<_>>();
        for topic in stale {
            self.handle
                .leave(topic)
                .await
                .map_err(|error| NetError::new(503, "network_unavailable", error.to_string()))?;
            self.joined.remove(&topic);
        }
        for topic in topics {
            let mode = (topic.server, topic.client);
            if self.joined.get(&topic.topic) == Some(&mode) {
                continue;
            }
            let mut options = JoinOpts::default();
            options.server = topic.server;
            options.client = topic.client;
            self.handle
                .join(topic.topic, options)
                .await
                .map_err(|error| NetError::new(503, "network_unavailable", error.to_string()))?;
            self.joined.insert(topic.topic, mode);
        }
        Ok(())
    }

    pub async fn next_connection(&mut self) -> Option<SwarmConnection> {
        self.connections.recv().await
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.handle.key_pair().public_key
    }

    pub fn handle(&self) -> &SwarmHandle {
        &self.handle
    }

    pub async fn shutdown(self) -> Result<(), NetError> {
        self.handle
            .destroy()
            .await
            .map_err(|error| NetError::new(503, "network_unavailable", error.to_string()))?;
        let _ = self.task.await;
        Ok(())
    }
}

impl NetworkDriver for HubNetwork {
    fn reconcile<'a>(&'a mut self, topics: &'a [NetworkTopic]) -> NetFuture<'a, ()> {
        Box::pin(self.reconcile_topics(topics))
    }

    fn stop(self) -> NetFuture<'static, ()> {
        Box::pin(self.shutdown())
    }
}
