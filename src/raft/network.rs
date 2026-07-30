//! Raft RPCs to other nodes: JSON over HTTP (reqwest) to their internal
//! server (`/raft/*`, see [`super::api`]).

use super::{SnapshotData, TypeConfig};
use openraft::errors::{
    NetworkError, RPCError, RaftError, ReplicationClosed, StreamingError, Unreachable,
};
use openraft::network::v2::RaftNetworkV2;
use openraft::network::{RPCOption, RaftNetworkFactory};
use openraft::raft::{
    AppendEntriesRequest, AppendError, AppendResult, ConflictHint, SnapshotResponse,
    TransferLeaderRequest, TransferLeaderResponse, VoteRequest, VoteResponse,
};
use openraft::type_config::alias::{LogIdOf, SnapshotOf, VoteOf};
use openraft::{NodeInfo, OptionalSend};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::future::Future;

type C = TypeConfig;

pub struct NetworkFactory {
    client: reqwest::Client,
}

impl NetworkFactory {
    pub fn new() -> color_eyre::Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder().no_proxy().build()?,
        })
    }
}

impl RaftNetworkFactory<C> for NetworkFactory {
    type Network = NetworkClient;

    /// Doesn't connect; requests connect lazily.
    async fn new_client(&mut self, _target: u64, node: &NodeInfo) -> Self::Network {
        NetworkClient {
            raft_addr: node.raft_addr.clone(),
            client: self.client.clone(),
        }
    }
}

pub struct NetworkClient {
    raft_addr: String,
    client: reqwest::Client,
}

impl NetworkClient {
    /// The remote replies with a JSON `Result<Resp, RaftError>`.
    async fn request<Req, Resp>(
        &self,
        rpc: &str,
        req: &Req,
        option: &RPCOption,
    ) -> Result<Resp, RPCError<C>>
    where
        Req: Serialize,
        Result<Resp, RaftError<C>>: DeserializeOwned,
    {
        let url = format!("http://{}/raft/{rpc}", self.raft_addr);
        let body = serde_json::to_vec(req).map_err(|e| RPCError::Network(NetworkError::new(&e)))?;

        let response = self
            .client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .timeout(option.soft_ttl())
            .send()
            .await
            .map_err(|e| {
                // Unreachable makes openraft back off instead of retrying at once.
                if e.is_connect() {
                    RPCError::Unreachable(Unreachable::new(&e))
                } else {
                    RPCError::Network(NetworkError::new(&e))
                }
            })?;

        let status = response.status();
        if !status.is_success() {
            return Err(RPCError::Network(NetworkError::from_string(format!(
                "HTTP {status} from {url}"
            ))));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|e| RPCError::Network(NetworkError::new(&e)))?;
        let result: Result<Resp, RaftError<C>> =
            serde_json::from_slice(&bytes).map_err(|e| RPCError::Network(NetworkError::new(&e)))?;

        // A remote RaftError here is fatal on that node (it stopped).
        result.map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))
    }
}

impl RaftNetworkV2<C> for NetworkClient {
    type SnapshotData = SnapshotData;

    async fn append_entries(
        &mut self,
        req: AppendEntriesRequest<C>,
        option: RPCOption,
    ) -> Result<AppendResult<C>, RPCError<C>> {
        let reply: AppendReply = self.request("append", &req, &option).await?;
        Ok(reply.into())
    }

    async fn vote(&mut self, req: VoteRequest<C>, option: RPCOption) -> Result<VoteResponse<C>, RPCError<C>> {
        self.request("vote", &req, &option).await
    }

    async fn pre_vote(&mut self, req: VoteRequest<C>, option: RPCOption) -> Result<VoteResponse<C>, RPCError<C>> {
        self.request("pre-vote", &req, &option).await
    }

    async fn full_snapshot(
        &mut self,
        vote: VoteOf<C>,
        snapshot: SnapshotOf<C, SnapshotData>,
        cancel: impl Future<Output = ReplicationClosed> + OptionalSend + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<C>, StreamingError<C>> {
        let req = (vote, snapshot.meta, snapshot.snapshot.into_inner());
        tokio::pin!(cancel);

        tokio::select! {
            closed = &mut cancel => Err(StreamingError::Closed(closed)),
            result = self.request("snapshot", &req, &option) => Ok(result?),
        }
    }

    async fn transfer_leader(
        &mut self,
        req: TransferLeaderRequest<C>,
        option: RPCOption,
    ) -> Result<TransferLeaderResponse<C>, RPCError<C>> {
        self.request("transfer-leader", &req, &option).await
    }
}

/// Wire format of an [`AppendResult`], which has no serde support itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AppendReply {
    Accepted(Option<LogIdOf<C>>),
    Conflict {
        log_id: LogIdOf<C>,
        hint: Option<Vec<LogIdOf<C>>>,
    },
    HigherVote(VoteOf<C>),
}

impl From<AppendResult<C>> for AppendReply {
    fn from(result: AppendResult<C>) -> Self {
        match result {
            Ok(log_id) => AppendReply::Accepted(log_id),
            Err(AppendError::Conflict { log_id, hint }) => AppendReply::Conflict {
                log_id,
                hint: hint.map(|hint| hint.log_ids),
            },
            Err(AppendError::HigherVote(vote)) => AppendReply::HigherVote(vote),
        }
    }
}

impl From<AppendReply> for AppendResult<C> {
    fn from(reply: AppendReply) -> Self {
        match reply {
            AppendReply::Accepted(log_id) => Ok(log_id),
            AppendReply::Conflict { log_id, hint } => Err(AppendError::Conflict {
                log_id,
                hint: hint.map(ConflictHint::new),
            }),
            AppendReply::HigherVote(vote) => Err(AppendError::HigherVote(vote)),
        }
    }
}
