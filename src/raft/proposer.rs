use super::{CommandResult, Raft, TypeConfig};
use crate::load_balancer::state::{Command, CommandResponse, NodeId};
use crate::server::SharedLoadBalancer;
use color_eyre::eyre::{bail, eyre};
use openraft::async_runtime::WatchReceiver;
use openraft::errors::{ClientWriteError, ForwardToLeader, RaftError};
use openraft::NodeInfo;
use std::time::Duration;
use tokio::time::{sleep, Instant};

type C = TypeConfig;

const PROPOSE_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone)]
pub struct Proposer {
    node_id: NodeId,
    raft: Raft,
    load_balancer: SharedLoadBalancer,
    http: reqwest::Client,
}

impl Proposer {
    pub fn new(node_id: NodeId, raft: Raft, load_balancer: SharedLoadBalancer) -> color_eyre::Result<Self> {
        Ok(Self {
            node_id,
            raft,
            load_balancer,
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(PROPOSE_TIMEOUT)
                .build()?,
        })
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn raft(&self) -> &Raft {
        &self.raft
    }

    pub fn is_leader(&self) -> bool {
        self.current_leader() == Some(self.node_id)
    }

    pub fn current_leader(&self) -> Option<NodeId> {
        self.raft.metrics().borrow_watched().current_leader
    }

    pub async fn wait_for_leader(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.current_leader().is_none() {
            if Instant::now() > deadline {
                return false;
            }
            sleep(RETRY_DELAY).await;
        }
        true
    }

    pub async fn propose(&self, command: Command) -> color_eyre::Result<CommandResponse> {
        self.load_balancer
            .read()
            .map_err(|e| eyre!(e.to_string()))?
            .check_locally(&command)?;

        let deadline = Instant::now() + PROPOSE_TIMEOUT;
        loop {
            let write = tokio::time::timeout_at(deadline, self.raft.client_write(command.clone()));
            let Ok(result) = write.await else {
                bail!("{command} not committed within {PROPOSE_TIMEOUT:?}: no majority of the cluster reachable");
            };
            let leader = match result {
                Ok(response) => return Ok(response.data?),
                Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward))) => forward,
                Err(e) => bail!("proposal failed: {e}"),
            };

            if let Some(node) = &leader.leader_node {
                if let Some(result) = self.forward(node, &command).await? {
                    return Ok(result?);
                }
            }

            if Instant::now() > deadline {
                bail!("no Raft leader available to accept {command}");
            }
            sleep(RETRY_DELAY).await;
        }
    }

    async fn forward(&self, leader: &NodeInfo, command: &Command) -> color_eyre::Result<Option<CommandResult>> {
        let url = format!("http://{}/cluster/write", leader.raft_addr);
        let response = match self.http.post(&url).json_body(command)?.send().await {
            Ok(response) => response,
            Err(e) => {
                log::warn!("Forwarding {command} to {url} failed: {e}");
                return Ok(None);
            }
        };

        match response.status() {
            status if status.is_success() => {
                let bytes = response.bytes().await?;
                Ok(Some(serde_json::from_slice(&bytes)?))
            }
            reqwest::StatusCode::MISDIRECTED_REQUEST => {
                let bytes = response.bytes().await?;
                let forward: Result<ForwardToLeader<C>, _> = serde_json::from_slice(&bytes);
                log::info!(
                    "{url} is no longer the leader (now: {:?})",
                    forward.ok().and_then(|f| f.leader_id)
                );
                Ok(None)
            }
            status => {
                let text = response.text().await.unwrap_or_default();
                bail!("leader rejected {command}: HTTP {status}: {text}")
            }
        }
    }
}

trait JsonBody: Sized {
    fn json_body<T: serde::Serialize>(self, value: &T) -> color_eyre::Result<Self>;
}

impl JsonBody for reqwest::RequestBuilder {
    fn json_body<T: serde::Serialize>(self, value: &T) -> color_eyre::Result<Self> {
        Ok(self
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(value)?))
    }
}
