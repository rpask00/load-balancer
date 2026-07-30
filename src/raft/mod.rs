//! Raft consensus for the balancer cluster (openraft).
//!
//! The replicated log carries [`Command`]s. Every node applies committed
//! commands to its [`LoadBalancer`](crate::load_balancer::load_balancer::LoadBalancer)
//! through [`StateMachineStore`], so all nodes end up with the same `LbState`.
//!
//! - [`log_store`]: in-memory Raft log and vote,
//! - [`state_machine`]: applies commands, builds and installs snapshots,
//! - [`network`]: Raft RPCs to other nodes over HTTP (reqwest),
//! - [`proposer`]: the write path: propose commands, forward to the leader,
//! - [`status`]: a summary of the cluster for the TUI,
//! - [`api`]: the internal HTTP server: Raft RPCs (`/raft/*`) and cluster
//!   administration (`/cluster/*`).

pub mod api;
pub mod log_store;
pub mod network;
pub mod proposer;
pub mod state_machine;
pub mod status;

use crate::load_balancer::state::{Command, CommandError, CommandResponse, NodeId};
use crate::server::SharedLoadBalancer;
use color_eyre::eyre::eyre;
use log_store::LogStore;
use network::NetworkFactory;
use state_machine::StateMachineStore;
use std::net::SocketAddr;
use std::sync::Arc;

/// What applying a command returns to the proposer.
pub type CommandResult = Result<CommandResponse, CommandError>;

/// Snapshots are the JSON-serialized `LbState`.
pub type SnapshotData = std::io::Cursor<Vec<u8>>;

openraft::declare_raft_types!(
    pub TypeConfig:
        D = Command,
        R = CommandResult,
        // raft_addr: Raft RPCs and cluster admin; data: the node's client HTTP address.
        Node = openraft::NodeInfo,
);

pub type Raft = openraft::Raft<TypeConfig, StateMachineStore>;

/// Membership entry for a node.
pub fn node_info(raft_addr: SocketAddr, http_addr: SocketAddr) -> openraft::NodeInfo {
    openraft::NodeInfo::new(raft_addr, http_addr)
}

/// Creates this node's Raft instance (uninitialized; see [`bootstrap`] and
/// [`join`]).
pub async fn start(node_id: NodeId, load_balancer: SharedLoadBalancer) -> color_eyre::Result<Raft> {
    let config = openraft::Config {
        cluster_name: "load-balancer".into(),
        heartbeat_interval: 250,
        election_timeout_min: 1000,
        election_timeout_max: 2000,
        enable_pre_vote: Some(true),
        ..Default::default()
    }
    .validate()
    .map_err(|e| eyre!("invalid Raft config: {e}"))?;

    openraft::Raft::new(
        node_id,
        Arc::new(config),
        NetworkFactory::new()?,
        LogStore::default(),
        StateMachineStore::new(load_balancer),
    )
    .await
    .map_err(|e| eyre!("failed to start Raft: {e}"))
}

/// Makes this node a one-node cluster (and its leader) unless it already
/// belongs to one. Used when the node is started without `--join`.
pub async fn bootstrap(
    raft: &Raft,
    node_id: NodeId,
    raft_addr: SocketAddr,
    http_addr: SocketAddr,
) -> color_eyre::Result<()> {
    if raft.is_initialized().await.map_err(|e| eyre!("{e}"))? {
        return Ok(());
    }
    let members = std::collections::BTreeMap::from([(node_id, node_info(raft_addr, http_addr))]);
    raft.initialize(members)
        .await
        .map_err(|e| eyre!("failed to initialize the cluster: {e}"))?;
    log::info!("Bootstrapped a new cluster with node {node_id}");
    Ok(())
}

/// Asks the cluster reachable at `target` (any member's raft address) to add
/// this node as a voter. Follows redirects to the leader and retries until it
/// succeeds, e.g. while the target is still starting or electing a leader.
pub async fn join(target: SocketAddr, me: api::NodeAddr) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("failed to build HTTP client");
    let body = serde_json::to_vec(&me).expect("NodeAddr serializes");
    let mut target = target.to_string();

    loop {
        let url = format!("http://{target}/cluster/join");
        let result = client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.clone())
            .send()
            .await;

        match result {
            Ok(response) if response.status().is_success() => {
                log::info!("Joined the cluster via {target} as node {}", me.node_id);
                return;
            }
            Ok(response) if response.status() == reqwest::StatusCode::MISDIRECTED_REQUEST => {
                let leader = response
                    .bytes()
                    .await
                    .ok()
                    .and_then(|b| serde_json::from_slice::<openraft::errors::ForwardToLeader<TypeConfig>>(&b).ok())
                    .and_then(|f| f.leader_node.map(|node| node.raft_addr));
                if let Some(leader) = leader {
                    log::info!("{target} is not the leader, joining via {leader}");
                    target = leader;
                    continue;
                }
            }
            Ok(response) => {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                log::warn!("Joining via {target} failed: HTTP {status}: {text}");
            }
            Err(e) => log::warn!("Joining via {target} failed: {e}"),
        }

        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}
