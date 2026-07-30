use crate::load_balancer::state::{
    Command, CommandError, CommandResponse, LbState, NodeId, WorkerId, WorkerKind, WorkerLifecycle,
    WorkerSpec,
};
use crate::load_balancer::strategy::{
    LoadBalancingPolicy, LoadBalancingStrategy, StrategyRegistry,
};
use crate::load_balancer::worker::{Worker, WorkerStatus};
use crate::raft::proposer::Proposer;
use color_eyre::eyre::eyre;
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;
use tokio::time::Instant;

/// Runtime side of a balancer node.
///
/// The configuration lives in the replicated [`LbState`] and changes only when
/// Raft applies a committed command ([`apply_committed`](Self::apply_committed)).
/// The runtime then reconciles itself: rebuilds the strategy, starts processes
/// for the workers this node owns, stops routing to draining ones.
///
/// Nothing here writes the state on its own initiative. Decisions such as
/// "this worker is idle, remove it" are returned to the caller, which proposes
/// them through Raft ([`Proposer`]).
pub struct LoadBalancer {
    /// This node. Only managed workers owned by it get a local process.
    node_id: NodeId,
    /// Where this node serves HTTP; its managed workers listen on the same IP.
    http_addr: SocketAddr,
    state: LbState,
    pub workers: Vec<Arc<Worker>>,
    pub strategy: Box<dyn LoadBalancingStrategy>,
    strategy_registry: StrategyRegistry,
    retiring: Vec<Arc<Worker>>,
    /// Owned workers whose process failed to start. Not retried; they are
    /// proposed for removal by [`prune_workers`].
    failed_to_start: BTreeSet<WorkerId>,
}

impl LoadBalancer {
    pub fn new(
        node_id: NodeId,
        http_addr: SocketAddr,
        policy: LoadBalancingPolicy,
    ) -> color_eyre::Result<Self> {
        let strategy_registry = StrategyRegistry::default();

        let strategy = strategy_registry
            .build(&policy)
            .ok_or_else(|| eyre!("Failed to initialize load balancing strategy!"))?;

        Ok(LoadBalancer {
            node_id,
            http_addr,
            state: LbState::new(policy),
            workers: vec![],
            strategy,
            strategy_registry,
            retiring: vec![],
            failed_to_start: BTreeSet::new(),
        })
    }

    pub fn state(&self) -> &LbState {
        &self.state
    }

    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    pub fn http_addr(&self) -> SocketAddr {
        self.http_addr
    }

    /// Command that adds a worker process run by this node.
    pub fn add_managed_worker(&self, name: String, num_threads: u8, port: Option<u16>) -> Command {
        Command::AddWorker {
            name,
            num_threads,
            kind: WorkerKind::Managed { owner: self.node_id },
            host: self.http_addr.ip(),
            port,
        }
    }

    /// Checks done by the proposing node before a command enters the log.
    /// They depend on this node's own settings and therefore can't live in the
    /// deterministic `LbState::apply`: a worker must not point at this node's
    /// HTTP listener (it would proxy to itself).
    pub fn check_locally(&self, command: &Command) -> color_eyre::Result<()> {
        if let Command::AddWorker {
            host,
            port: Some(port),
            ..
        } = command
        {
            let same_host = *host == self.http_addr.ip() || host.is_loopback();
            if *port == self.http_addr.port() && same_host {
                return Err(eyre!("port {port} is this balancer's own port"));
            }
        }
        Ok(())
    }

    fn owns(&self, spec: &WorkerSpec) -> bool {
        spec.is_owned_by(self.node_id)
    }

    /// Applies a command committed by Raft. No local checks and no local
    /// rollback: every node must apply the same entries the same way. A worker
    /// process that fails to start is remembered and later proposed for
    /// removal.
    pub fn apply_committed(&mut self, command: Command) -> Result<CommandResponse, CommandError> {
        let response = self.state.apply(command);
        self.reconcile();
        response
    }

    /// Replaces the whole state with one received in a Raft snapshot.
    pub fn install_state(&mut self, state: LbState) {
        self.state = state;
        self.reconcile();
    }

    /// Brings the runtime in line with `self.state`.
    fn reconcile(&mut self) {
        if self.strategy.policy() != self.state.policy {
            match self.strategy_registry.build(&self.state.policy) {
                Some(strategy) => self.strategy = strategy,
                None => log::error!("No strategy registered for {}", self.state.policy),
            }
        }

        let mut current: BTreeMap<WorkerId, Arc<Worker>> =
            self.workers.drain(..).map(|w| (w.id, w)).collect();
        self.failed_to_start
            .retain(|id| self.state.workers.contains_key(id));

        for (&id, spec) in &self.state.workers {
            let worker = match current.remove(&id) {
                Some(worker) => worker,
                None if self.failed_to_start.contains(&id) => continue,
                None => match Worker::new(id, spec, spec.is_owned_by(self.node_id)) {
                    Ok(worker) => Arc::new(worker),
                    Err(e) => {
                        log::error!("Worker {id} ({}) failed to start: {e}", spec.name);
                        self.failed_to_start.insert(id);
                        continue;
                    }
                },
            };

            if spec.lifecycle == WorkerLifecycle::Draining && worker.is_running() {
                let _ = worker.close();
            }

            self.workers.push(worker);
        }

        for worker in current.into_values() {
            // Without a local process there is nothing to stop.
            if worker.has_process() && worker.status() != WorkerStatus::Closed {
                let _ = worker.close();
                self.retiring.push(worker);
            }
        }
    }

    /// What this node should do about its workers now:
    /// - `to_close`: workers to start draining: own processes that died, and
    ///   own workers that never started,
    /// - `to_remove`: workers that failed to start and are already draining
    ///   (nothing to shut down),
    /// - `finished`: draining, idle workers to shut down and then remove: own
    ///   processes, plus external workers when `is_leader` (one node is enough).
    ///
    /// Draining workers of other nodes are left to their owner.
    fn plan_cleanup(&mut self, is_leader: bool) -> CleanupPlan {
        let lifecycle = |id: &WorkerId| self.state.workers.get(id).map(|spec| spec.lifecycle);

        let mut to_close: Vec<WorkerId> = self
            .workers
            .iter()
            .filter(|w| w.has_process() && w.status() == WorkerStatus::NotResponding)
            .map(|w| w.id)
            .filter(|id| lifecycle(id) == Some(WorkerLifecycle::Active))
            .collect();

        let mut to_remove = vec![];
        for id in &self.failed_to_start {
            match lifecycle(id) {
                Some(WorkerLifecycle::Active) => to_close.push(*id),
                Some(WorkerLifecycle::Draining) => to_remove.push(*id),
                None => {}
            }
        }

        let mut finished: Vec<Arc<Worker>> = self
            .retiring
            .extract_if(.., |w| Arc::strong_count(w) == 1)
            .collect();

        finished.extend(
            self.workers
                .iter()
                .filter(|w| Arc::strong_count(w) == 1)
                .filter(|w| {
                    self.state.workers.get(&w.id).is_some_and(|spec| {
                        spec.lifecycle == WorkerLifecycle::Draining
                            && (self.owns(spec) || (is_leader && spec.kind == WorkerKind::External))
                    })
                })
                .cloned(),
        );

        CleanupPlan {
            to_close,
            to_remove,
            finished,
        }
    }

    fn owned_active_workers(&self) -> Vec<WorkerId> {
        self.state
            .active_workers()
            .filter(|(_, spec)| self.owns(spec))
            .map(|(&id, _)| id)
            .collect()
    }

    fn has_local_processes(&self) -> bool {
        self.state.workers.values().any(|spec| self.owns(spec)) || !self.retiring.is_empty()
    }
}

struct CleanupPlan {
    to_close: Vec<WorkerId>,
    to_remove: Vec<WorkerId>,
    finished: Vec<Arc<Worker>>,
}

fn lock_err<E: std::fmt::Display>(e: E) -> color_eyre::Report {
    eyre!("load balancer lock poisoned: {e}")
}

/// Runs every worker's health check without holding the lock during the
/// (possibly slow) probes. Weak references keep the connection counts
/// (`Arc::strong_count`) used by the strategies undisturbed.
pub fn health_check(load_balancer: &RwLock<LoadBalancer>) -> color_eyre::Result<()> {
    let workers: Vec<Weak<Worker>> = load_balancer
        .read()
        .map_err(lock_err)?
        .workers
        .iter()
        .map(Arc::downgrade)
        .collect();

    for worker in workers.iter().filter_map(Weak::upgrade) {
        worker.health_check();
    }

    Ok(())
}

/// Closes dead workers, shuts down idle draining ones and removes them from
/// the replicated state. All state changes are proposed through Raft; the lock
/// is never held while proposing or waiting for a process to exit. Failed
/// proposals are simply retried on the next run.
pub async fn prune_workers(
    load_balancer: &RwLock<LoadBalancer>,
    proposer: &Proposer,
) -> color_eyre::Result<()> {
    let plan = load_balancer
        .write()
        .map_err(lock_err)?
        .plan_cleanup(proposer.is_leader());

    for id in plan.to_close {
        if let Err(e) = proposer.propose(Command::CloseWorker(id)).await {
            log::warn!("Failed to close worker {id}: {e}");
        }
    }
    for id in plan.to_remove {
        if let Err(e) = proposer.propose(Command::RemoveWorker(id)).await {
            log::warn!("Failed to remove worker {id}: {e}");
        }
    }

    for worker in plan.finished {
        if let Err(e) = worker.shutdown().await {
            log::error!("Failed to shut down {}: {}", worker.name, e);
        }

        let still_registered = load_balancer
            .read()
            .map_err(lock_err)?
            .state()
            .workers
            .contains_key(&worker.id);
        if still_registered {
            if let Err(e) = proposer.propose(Command::RemoveWorker(worker.id)).await {
                log::warn!("Failed to remove {}: {}", worker.name, e);
            }
        }
    }

    Ok(())
}

/// Stops the worker processes run by this node, through the cluster: they are
/// closed and removed via Raft, so the other nodes stop routing to them.
/// External workers and workers of other nodes stay registered.
///
/// If the cluster can't commit within `timeout` (e.g. no quorum), the local
/// processes are stopped directly so none is left behind.
pub async fn shutdown(
    load_balancer: &RwLock<LoadBalancer>,
    proposer: &Proposer,
    timeout: Duration,
) -> color_eyre::Result<()> {
    let deadline = Instant::now() + timeout;

    let graceful = async {
        let active = load_balancer.read().map_err(lock_err)?.owned_active_workers();
        for id in active {
            proposer.propose(Command::CloseWorker(id)).await?;
        }

        loop {
            prune_workers(load_balancer, proposer).await?;
            if !load_balancer.read().map_err(lock_err)?.has_local_processes() {
                return Ok::<(), color_eyre::Report>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    match tokio::time::timeout_at(deadline, graceful).await {
        Ok(result) => result,
        Err(_) => {
            log::warn!("Cluster didn't confirm the shutdown in time; stopping local workers directly");
            let local: Vec<Arc<Worker>> = {
                let lb = load_balancer.read().map_err(lock_err)?;
                lb.workers
                    .iter()
                    .chain(lb.retiring.iter())
                    .filter(|w| w.has_process())
                    .cloned()
                    .collect()
            };
            for worker in local {
                let _ = worker.shutdown().await;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    const ME: NodeId = 1;
    const OTHER: NodeId = 2;
    const HOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn add(lb: &mut LoadBalancer, kind: WorkerKind, port: u16) -> WorkerId {
        match lb.apply_committed(Command::AddWorker {
            name: "w".into(),
            num_threads: 2,
            kind,
            host: HOST,
            port: Some(port),
        }) {
            Ok(CommandResponse::WorkerAdded { id, .. }) => id,
            other => panic!("unexpected result: {other:?}"),
        }
    }

    fn balancer_with_foreign_workers() -> (LoadBalancer, WorkerId, WorkerId) {
        let addr = SocketAddr::new(HOST, 1337);
        let mut lb = LoadBalancer::new(ME, addr, LoadBalancingPolicy::RoundRobin).unwrap();
        let remote = add(&mut lb, WorkerKind::Managed { owner: OTHER }, 5001);
        let external = add(&mut lb, WorkerKind::External, 5002);
        (lb, remote, external)
    }

    fn finished_ids(plan: &CleanupPlan) -> Vec<WorkerId> {
        plan.finished.iter().map(|w| w.id).collect()
    }

    #[test]
    fn only_owned_workers_get_a_local_process() {
        let (lb, _, _) = balancer_with_foreign_workers();
        assert_eq!(lb.workers.len(), 2);
        assert!(lb.workers.iter().all(|w| !w.has_process()));
    }

    #[test]
    fn draining_foreign_workers_are_left_to_their_owner_and_external_to_the_leader() {
        let (mut lb, remote, external) = balancer_with_foreign_workers();
        lb.apply_committed(Command::CloseWorker(remote)).unwrap();
        lb.apply_committed(Command::CloseWorker(external)).unwrap();

        assert!(finished_ids(&lb.plan_cleanup(false)).is_empty());
        assert_eq!(finished_ids(&lb.plan_cleanup(true)), vec![external]);
        // Both stop receiving traffic.
        assert!(lb.workers.iter().all(|w| !w.is_running()));
    }

    #[test]
    fn workers_that_fail_to_start_are_closed_then_removed() {
        let addr = SocketAddr::new(HOST, 1337);
        let mut lb = LoadBalancer::new(ME, addr, LoadBalancingPolicy::RoundRobin).unwrap();
        // Owned by this node, so it tries to start a process; the binary next
        // to the test executable doesn't exist.
        std::env::set_var("LB_WORKER_PATH", "/nonexistent/lb_worker");
        let id = add(&mut lb, WorkerKind::Managed { owner: ME }, 5003);

        assert!(lb.workers.is_empty(), "no runtime handle for a failed start");
        let plan = lb.plan_cleanup(false);
        assert_eq!(plan.to_close, vec![id]);

        lb.apply_committed(Command::CloseWorker(id)).unwrap();
        let plan = lb.plan_cleanup(false);
        assert_eq!(plan.to_remove, vec![id]);
        assert!(plan.to_close.is_empty());

        lb.apply_committed(Command::RemoveWorker(id)).unwrap();
        assert!(lb.failed_to_start.is_empty());
    }

    #[test]
    fn rejects_workers_pointing_at_own_listener() {
        let (lb, _, _) = balancer_with_foreign_workers();
        for kind in [WorkerKind::Managed { owner: ME }, WorkerKind::External] {
            let command = Command::AddWorker {
                name: "loop".into(),
                num_threads: 1,
                kind,
                host: HOST,
                port: Some(1337),
            };
            assert!(lb.check_locally(&command).is_err());
        }
    }
}
