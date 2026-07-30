//! The single write path of a node: every state change is proposed to Raft
//! and takes effect only once it is committed and applied on all nodes.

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

/// How long a proposal keeps retrying while there is no leader (election).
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

    /// Waits until some node is known to be the leader.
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

    /// Proposes `command` and waits until it is applied. On a follower the
    /// command is forwarded to the leader. While there is no leader (e.g.
    /// during an election) it retries for up to [`PROPOSE_TIMEOUT`].
    ///
    /// Must not be called while holding the load balancer lock: applying the
    /// command needs it.
    pub async fn propose(&self, command: Command) -> color_eyre::Result<CommandResponse> {
        self.load_balancer
            .read()
            .map_err(|e| eyre!(e.to_string()))?
            .check_locally(&command)?;

        let deadline = Instant::now() + PROPOSE_TIMEOUT;
        loop {
            let leader = match self.raft.client_write(command.clone()).await {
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

    /// Sends the command to the leader's `/cluster/write`. `None` means that
    /// node is no longer the leader; the caller retries.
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

/// `RequestBuilder::json` needs reqwest's `json` feature; this does the same
/// with serde_json.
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
