use super::network::AppendReply;
use super::{node_info, Raft, SnapshotData, TypeConfig};
use crate::load_balancer::state::{Command, NodeId};
use crate::server::SharedLoadBalancer;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use openraft::async_runtime::WatchReceiver;
use openraft::errors::{ClientWriteError, RaftError};
use openraft::raft::{TransferLeaderRequest, VoteRequest};
use openraft::type_config::alias::{SnapshotMetaOf, VoteOf};
use openraft::{ChangeMembers, NodeInfo, Snapshot};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;

type C = TypeConfig;

pub struct RaftApp {
    pub node_id: NodeId,
    pub raft_addr: SocketAddr,
    pub http_addr: SocketAddr,
    pub raft: Raft,
    pub load_balancer: SharedLoadBalancer,
}

type AppState = Arc<RaftApp>;

pub fn router(app: AppState) -> Router {
    Router::new()
        .route("/raft/append", post(append))
        .route("/raft/vote", post(vote))
        .route("/raft/pre-vote", post(pre_vote))
        .route("/raft/snapshot", post(snapshot))
        .route("/raft/transfer-leader", post(transfer_leader))
        .route("/cluster/init", post(init))
        .route("/cluster/join", post(join))
        .route("/cluster/add-learner", post(add_learner))
        .route("/cluster/change-membership", post(change_membership))
        .route("/cluster/metrics", get(metrics))
        .route("/cluster/state", get(state))
        .route("/cluster/write", post(write))
        .with_state(app)
}

async fn append(
    State(app): State<AppState>,
    Json(req): Json<openraft::raft::AppendEntriesRequest<C>>,
) -> Response {
    Json(app.raft.append_entries(req).await.map(AppendReply::from)).into_response()
}

async fn vote(State(app): State<AppState>, Json(req): Json<VoteRequest<C>>) -> Response {
    Json(app.raft.vote(req).await).into_response()
}

async fn pre_vote(State(app): State<AppState>, Json(req): Json<VoteRequest<C>>) -> Response {
    Json(app.raft.pre_vote(req).await).into_response()
}

async fn snapshot(
    State(app): State<AppState>,
    Json((vote, meta, data)): Json<(VoteOf<C>, SnapshotMetaOf<C>, Vec<u8>)>,
) -> Response {
    let snapshot = Snapshot {
        meta,
        snapshot: SnapshotData::new(data),
    };
    let result = app
        .raft
        .install_full_snapshot(vote, snapshot)
        .await
        .map_err(RaftError::<C>::Fatal);
    Json(result).into_response()
}

async fn transfer_leader(
    State(app): State<AppState>,
    Json(req): Json<TransferLeaderRequest<C>>,
) -> Response {
    let result = app
        .raft
        .handle_transfer_leader(req)
        .await
        .map_err(RaftError::<C>::Fatal);
    Json(result).into_response()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NodeAddr {
    pub node_id: NodeId,
    pub raft_addr: SocketAddr,
    pub http_addr: SocketAddr,
}

fn raft_error<E: Serialize>(e: RaftError<C, E>) -> Response {
    let status = match &e {
        RaftError::APIError(_) => StatusCode::CONFLICT,
        RaftError::Fatal(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, Json(e)).into_response()
}

async fn init(State(app): State<AppState>, body: axum::body::Bytes) -> Response {
    let members: Vec<NodeAddr> = if body.is_empty() {
        vec![]
    } else {
        match serde_json::from_slice(&body) {
            Ok(members) => members,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    };

    let mut nodes: BTreeMap<NodeId, NodeInfo> = members
        .into_iter()
        .map(|m| (m.node_id, node_info(m.raft_addr, m.http_addr)))
        .collect();
    if nodes.is_empty() {
        nodes.insert(app.node_id, node_info(app.raft_addr, app.http_addr));
    }

    match app.raft.initialize(nodes).await {
        Ok(()) => (StatusCode::OK, Json("initialized")).into_response(),
        Err(e) => raft_error(e),
    }
}

async fn join(State(app): State<AppState>, Json(node): Json<NodeAddr>) -> Response {
    let info = node_info(node.raft_addr, node.http_addr);
    if let Err(e) = app.raft.add_learner(node.node_id, info, true).await {
        return client_write_error(e);
    }

    let change = ChangeMembers::<NodeId, NodeInfo>::AddVoterIds(BTreeSet::from([node.node_id]));
    match app.raft.change_membership(change, false).await {
        Ok(response) => Json(response).into_response(),
        Err(e) => client_write_error(e),
    }
}

fn client_write_error(e: RaftError<C, ClientWriteError<C>>) -> Response {
    match e {
        RaftError::APIError(ClientWriteError::ForwardToLeader(forward)) => {
            (StatusCode::MISDIRECTED_REQUEST, Json(forward)).into_response()
        }
        e => raft_error(e),
    }
}

async fn add_learner(State(app): State<AppState>, Json(node): Json<NodeAddr>) -> Response {
    let info = node_info(node.raft_addr, node.http_addr);
    match app.raft.add_learner(node.node_id, info, true).await {
        Ok(response) => Json(response).into_response(),
        Err(e) => raft_error(e),
    }
}

async fn change_membership(
    State(app): State<AppState>,
    Json(voters): Json<BTreeSet<NodeId>>,
) -> Response {
    let change = ChangeMembers::<NodeId, NodeInfo>::ReplaceAllVoters(voters);
    match app.raft.change_membership(change, false).await {
        Ok(response) => Json(response).into_response(),
        Err(e) => raft_error(e),
    }
}

async fn metrics(State(app): State<AppState>) -> Response {
    let metrics = app.raft.metrics().borrow_watched().clone();
    Json(metrics).into_response()
}

async fn state(State(app): State<AppState>) -> Response {
    match app.load_balancer.read() {
        Ok(load_balancer) => Json(load_balancer.state().clone()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn write(State(app): State<AppState>, Json(command): Json<Command>) -> Response {
    match app.raft.client_write(command).await {
        Ok(response) => Json(response.data).into_response(),
        Err(e) => client_write_error(e),
    }
}
