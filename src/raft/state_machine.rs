//! Raft state machine: applies committed [`Command`]s to the node's
//! `LoadBalancer` (state + runtime reconcile) and snapshots its `LbState`.

use super::{CommandResult, SnapshotData, TypeConfig};
use crate::load_balancer::state::{CommandResponse, LbState};
use crate::server::SharedLoadBalancer;
use futures::{Stream, TryStreamExt};
use openraft::storage::{EntryResponder, RaftStateMachine};
use openraft::type_config::alias::{LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::{EntryPayload, OptionalSend, RaftSnapshotBuilder};
use std::io;
use std::io::Cursor;
use std::sync::Arc;
use tokio::sync::Mutex;

type C = TypeConfig;

#[derive(Clone)]
pub struct StateMachineStore {
    load_balancer: SharedLoadBalancer,
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    last_applied: Option<LogIdOf<C>>,
    last_membership: StoredMembershipOf<C>,
    current_snapshot: Option<StoredSnapshot>,
}

struct StoredSnapshot {
    meta: SnapshotMetaOf<C>,
    data: Vec<u8>,
}

fn io_error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

impl StateMachineStore {
    pub fn new(load_balancer: SharedLoadBalancer) -> Self {
        Self {
            load_balancer,
            inner: Arc::default(),
        }
    }
}

impl RaftSnapshotBuilder<C> for StateMachineStore {
    type SnapshotData = SnapshotData;

    async fn build_snapshot(&mut self) -> Result<SnapshotOf<C, SnapshotData>, io::Error> {
        // Holding `inner` keeps `last_applied` and the state in step: `apply`
        // needs the same lock.
        let mut inner = self.inner.lock().await;

        let data = {
            let load_balancer = self.load_balancer.read().map_err(io_error)?;
            serde_json::to_vec(load_balancer.state()).map_err(io_error)?
        };

        let meta = SnapshotMetaOf::<C> {
            last_log_id: inner.last_applied,
            last_membership: inner.last_membership.clone(),
        };
        inner.current_snapshot = Some(StoredSnapshot {
            meta: meta.clone(),
            data: data.clone(),
        });

        Ok(SnapshotOf::<C, SnapshotData> {
            meta,
            snapshot: Cursor::new(data),
        })
    }
}

impl RaftStateMachine<C> for StateMachineStore {
    type SnapshotData = SnapshotData;
    type SnapshotBuilder = Self;

    async fn applied_state(&mut self) -> Result<(Option<LogIdOf<C>>, StoredMembershipOf<C>), io::Error> {
        let inner = self.inner.lock().await;
        Ok((inner.last_applied, inner.last_membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: Stream<Item = Result<EntryResponder<C>, io::Error>> + Unpin + OptionalSend,
    {
        let mut inner = self.inner.lock().await;

        while let Some((entry, responder)) = entries.try_next().await? {
            inner.last_applied = Some(entry.log_id);

            let result: CommandResult = match entry.payload {
                EntryPayload::Blank => Ok(CommandResponse::Done),
                EntryPayload::Normal(command) => {
                    log::info!("Applying {command} (log {})", entry.log_id);
                    let mut load_balancer = self.load_balancer.write().map_err(io_error)?;
                    load_balancer.apply_committed(command)
                }
                EntryPayload::Membership(membership) => {
                    inner.last_membership =
                        StoredMembershipOf::<C>::new(Some(entry.log_id), membership);
                    Ok(CommandResponse::Done)
                }
            };

            if let Some(responder) = responder {
                responder.send(result);
            }
        }

        Ok(())
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<C>,
        snapshot: SnapshotData,
    ) -> Result<(), io::Error> {
        let data = snapshot.into_inner();
        let state: LbState = serde_json::from_slice(&data).map_err(io_error)?;

        let mut inner = self.inner.lock().await;
        self.load_balancer
            .write()
            .map_err(io_error)?
            .install_state(state);

        inner.last_applied = meta.last_log_id;
        inner.last_membership = meta.last_membership.clone();
        inner.current_snapshot = Some(StoredSnapshot {
            meta: meta.clone(),
            data,
        });
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<SnapshotOf<C, SnapshotData>>, io::Error> {
        let inner = self.inner.lock().await;
        Ok(inner.current_snapshot.as_ref().map(|snapshot| SnapshotOf::<C, SnapshotData> {
            meta: snapshot.meta.clone(),
            snapshot: Cursor::new(snapshot.data.clone()),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load_balancer::load_balancer::LoadBalancer;
    use crate::load_balancer::state::{Command, WorkerKind};
    use crate::load_balancer::strategy::LoadBalancingPolicy;
    use openraft::entry::RaftEntry;
    use openraft::testing::log_id;
    use openraft::type_config::alias::EntryOf;
    use std::sync::RwLock;

    fn store() -> (StateMachineStore, SharedLoadBalancer) {
        let addr = "127.0.0.1:1337".parse().unwrap();
        let lb = LoadBalancer::new(1, addr, LoadBalancingPolicy::LeastConnections).unwrap();
        let lb = Arc::new(RwLock::new(lb));
        (StateMachineStore::new(Arc::clone(&lb)), lb)
    }

    fn entry(index: u64, command: Command) -> Result<EntryResponder<C>, io::Error> {
        Ok((EntryOf::<C>::new_normal(log_id::<C>(1, 1, index), command), None))
    }

    // External workers only: no processes are started.
    fn commands() -> Vec<Command> {
        vec![
            Command::AddWorker {
                name: "a".into(),
                num_threads: 2,
                kind: WorkerKind::External,
                host: "10.0.0.5".parse().unwrap(),
                port: Some(8080),
            },
            Command::SetStrategy(LoadBalancingPolicy::RoundRobin),
            Command::AddWorker {
                name: "b".into(),
                num_threads: 0, // rejected by the state machine, still applied as a no-op
                kind: WorkerKind::External,
                host: "10.0.0.6".parse().unwrap(),
                port: Some(8080),
            },
        ]
    }

    #[tokio::test]
    async fn applies_committed_commands_to_the_load_balancer() {
        let (mut sm, lb) = store();
        let entries = commands().into_iter().enumerate().map(|(i, c)| entry(i as u64 + 1, c));
        sm.apply(futures::stream::iter(entries)).await.unwrap();

        {
            let lb = lb.read().unwrap();
            assert_eq!(lb.state().policy, LoadBalancingPolicy::RoundRobin);
            assert_eq!(lb.state().workers.len(), 1);
            assert_eq!(lb.workers.len(), 1, "runtime reconciled with the state");
        }

        let (applied, _) = sm.applied_state().await.unwrap();
        assert_eq!(applied.map(|id| id.index), Some(3));
    }

    #[tokio::test]
    async fn snapshot_round_trip_reproduces_the_state() {
        let (mut leader, leader_lb) = store();
        let entries = commands().into_iter().enumerate().map(|(i, c)| entry(i as u64 + 1, c));
        leader.apply(futures::stream::iter(entries)).await.unwrap();

        let snapshot = leader.get_snapshot_builder().await.build_snapshot().await.unwrap();

        let (mut follower, follower_lb) = store();
        follower
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();

        assert_eq!(
            follower_lb.read().unwrap().state(),
            leader_lb.read().unwrap().state()
        );
        assert_eq!(follower_lb.read().unwrap().workers.len(), 1);
        assert_eq!(
            follower.applied_state().await.unwrap().0,
            leader.applied_state().await.unwrap().0
        );
        assert!(follower.get_current_snapshot().await.unwrap().is_some());
    }
}
