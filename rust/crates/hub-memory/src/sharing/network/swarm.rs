//! The task that owns the swarm: it applies the topics and hands out the connections.

use hub_net::{HubNetwork, NetError, NetworkConfig, NetworkTopic, SwarmConnection};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

enum Command {
    Reconcile(Vec<NetworkTopic>, oneshot::Sender<Result<(), NetError>>),
}

pub(super) struct Swarm {
    commands: mpsc::UnboundedSender<Command>,
    task: JoinHandle<()>,
    pub public_key: [u8; 32],
}

impl Swarm {
    pub async fn start(
        config: NetworkConfig,
        connected: impl Fn(SwarmConnection) + Send + 'static,
    ) -> Result<Self, NetError> {
        let mut network = HubNetwork::start(config).await?;
        let public_key = network.public_key();
        let (commands, mut received) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    command = received.recv() => match command {
                        Some(Command::Reconcile(topics, done)) => {
                            let _ = done.send(network.reconcile_topics(&topics).await);
                        }
                        None => break,
                    },
                    connection = network.next_connection() => match connection {
                        Some(connection) => connected(connection),
                        None => break,
                    },
                }
            }
            let _ = network.shutdown().await;
        });
        Ok(Self {
            commands,
            task,
            public_key,
        })
    }

    pub fn alive(&self) -> bool {
        !self.task.is_finished()
    }

    /// Joins and leaves until the swarm holds exactly `topics`.
    pub async fn reconcile(&self, topics: Vec<NetworkTopic>) -> Result<(), NetError> {
        let lost = || NetError::new(503, "network_unavailable", "La red P2P no está disponible");
        let (done, result) = oneshot::channel();
        self.commands
            .send(Command::Reconcile(topics, done))
            .map_err(|_| lost())?;
        result.await.map_err(|_| lost())?
    }

    pub async fn shutdown(self) {
        drop(self.commands);
        let _ = self.task.await;
    }
}
