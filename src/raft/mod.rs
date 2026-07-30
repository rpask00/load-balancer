//! Raft consensus for the balancer cluster (openraft).
//!
//! The replicated log carries [`Command`]s. Every node applies committed
//! commands to its [`LoadBalancer`](crate::load_balancer::load_balancer::LoadBalancer)
//! through [`StateMachineStore`], so all nodes end up with the same `LbState`.
//!
//! - [`log_store`]: in-memory Raft log and vote,
//! - [`state_machine`]: applies commands, builds and installs snapshots,
//! - [`network`]: Raft RPCs to other nodes over HTTP (reqwest),
//! - [`api`]: the internal HTTP server: Raft RPCs (`/raft/*`) and cluster
//!   administration (`/cluster/*`).

pub mod api;
pub mod log_store;
pub mod network;
pub mod state_machine;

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

/// Creates this node's Raft instance. The node starts uninitialized; it joins
/// a cluster through `/cluster/init` (first node) or by being added as a
/// learner by the leader.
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
