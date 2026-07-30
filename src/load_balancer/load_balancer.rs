use crate::load_balancer::state::{
    Command, CommandError, CommandResponse, LbState, NodeId, WorkerId, WorkerKind, WorkerLifecycle, WorkerSpec,
};
use crate::load_balancer::strategy::{
    LoadBalancingPolicy, LoadBalancingStrategy, StrategyRegistry,
};
use crate::load_balancer::worker::{Worker, WorkerStatus};
use color_eyre::eyre::eyre;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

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

    /// Checks that depend on this node's own settings and therefore can't live
    /// in the deterministic `LbState::apply`: a worker must not point at this
    /// node's HTTP listener (it would proxy to itself).
    fn check_locally(&self, command: &Command) -> color_eyre::Result<()> {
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

    pub fn execute(&mut self, command: Command) -> color_eyre::Result<CommandResponse> {
        self.check_locally(&command)?;
        let response = self.state.apply(command)?;

        let failures = self.reconcile();
        if let Some((_, first_error)) = failures.first() {
            let error = eyre!("{first_error}");
            // The worker is in the state but its process could not start:
            // take it out again so its port is freed.
            for (id, _) in &failures {
                let _ = self.state.apply(Command::CloseWorker(*id));
                let _ = self.state.apply(Command::RemoveWorker(*id));
            }
            self.reconcile();
            return Err(error);
        }

        Ok(response)
    }

    /// Applies a command committed by Raft. Unlike [`execute`](Self::execute)
    /// there are no local checks and no local rollback: every node must apply
    /// the same entries the same way. A worker process that fails to start is
    /// only logged here (removing it is a decision to propose, not to apply).
    pub fn apply_committed(&mut self, command: Command) -> Result<CommandResponse, CommandError> {
        let response = self.state.apply(command);
        self.reconcile_and_log();
        response
    }

    /// Replaces the whole state with one received in a Raft snapshot.
    pub fn install_state(&mut self, state: LbState) {
        self.state = state;
        self.reconcile_and_log();
    }

    fn reconcile_and_log(&mut self) {
        for (id, error) in self.reconcile() {
            log::error!("Worker {id} failed to start: {error}");
        }
    }

    /// Brings the runtime in line with `self.state`. Returns the workers whose
    /// process failed to start.
    fn reconcile(&mut self) -> Vec<(WorkerId, color_eyre::Report)> {
        if self.strategy.policy() != self.state.policy {
            match self.strategy_registry.build(&self.state.policy) {
                Some(strategy) => self.strategy = strategy,
                None => log::error!("No strategy registered for {}", self.state.policy),
            }
        }

        let mut current: BTreeMap<WorkerId, Arc<Worker>> =
            self.workers.drain(..).map(|w| (w.id, w)).collect();
        let mut failures = vec![];

        for (&id, spec) in &self.state.workers {
            let worker = match current.remove(&id) {
                Some(worker) => worker,
                None => match Worker::new(id, spec, spec.is_owned_by(self.node_id)) {
                    Ok(worker) => Arc::new(worker),
                    Err(e) => {
                        failures.push((id, e));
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

        failures
    }

    /// Workers this node should finish now: draining, idle, and either run by
    /// this node or external. Draining workers of other nodes are left to
    /// their owner. A local process that died is moved to `Draining` first.
    fn take_finished_workers(&mut self) -> Vec<Arc<Worker>> {
        let dead: Vec<WorkerId> = self
            .workers
            .iter()
            .filter(|w| w.has_process() && w.status() == WorkerStatus::NotResponding)
            .filter(|w| {
                self.state
                    .workers
                    .get(&w.id)
                    .is_some_and(|spec| spec.lifecycle == WorkerLifecycle::Active)
            })
            .map(|w| w.id)
            .collect();
        for id in dead {
            if let Err(e) = self.execute(Command::CloseWorker(id)) {
                log::error!("Failed to close dead worker {id}: {e}");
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
                            && (self.owns(spec) || spec.kind == WorkerKind::External)
                    })
                })
                .cloned(),
        );

        finished
    }

    fn has_local_processes(&self) -> bool {
        self.state.workers.values().any(|spec| self.owns(spec)) || !self.retiring.is_empty()
    }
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

pub async fn prune_workers(load_balancer: &RwLock<LoadBalancer>) -> color_eyre::Result<()> {
    let finished = load_balancer
        .write()
        .map_err(lock_err)?
        .take_finished_workers();

    for worker in finished {
        if let Err(e) = worker.shutdown().await {
            log::error!("Failed to shut down {}: {}", worker.name, e);
        }

        let mut load_balancer = load_balancer.write().map_err(lock_err)?;
        if load_balancer.state().workers.contains_key(&worker.id) {
            if let Err(e) = load_balancer.execute(Command::RemoveWorker(worker.id)) {
                log::error!("Failed to remove {}: {}", worker.name, e);
            }
        }
    }

    Ok(())
}

/// Stops the worker processes run by this node and waits until they exit.
/// External workers and workers of other nodes stay registered.
pub async fn shutdown(load_balancer: &RwLock<LoadBalancer>) -> color_eyre::Result<()> {
    {
        let mut load_balancer = load_balancer.write().map_err(lock_err)?;
        let active: Vec<WorkerId> = load_balancer
            .state()
            .active_workers()
            .filter(|(_, spec)| load_balancer.owns(spec))
            .map(|(&id, _)| id)
            .collect();
        for id in active {
            load_balancer.execute(Command::CloseWorker(id))?;
        }
    }

    loop {
        prune_workers(load_balancer).await?;

        if !load_balancer.read().map_err(lock_err)?.has_local_processes() {
            return Ok(());
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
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
        match lb.execute(Command::AddWorker {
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

    #[test]
    fn only_owned_workers_get_a_local_process() {
        let (lb, _, _) = balancer_with_foreign_workers();
        assert_eq!(lb.workers.len(), 2);
        assert!(lb.workers.iter().all(|w| !w.has_process()));
    }

    #[test]
    fn draining_workers_of_other_nodes_are_left_to_their_owner() {
        let (mut lb, remote, external) = balancer_with_foreign_workers();
        lb.execute(Command::CloseWorker(remote)).unwrap();
        lb.execute(Command::CloseWorker(external)).unwrap();

        let finished: Vec<WorkerId> = lb.take_finished_workers().iter().map(|w| w.id).collect();
        assert_eq!(finished, vec![external]);
        // Both stop receiving traffic.
        assert!(lb.workers.iter().all(|w| !w.is_running()));
    }

    #[test]
    fn rejects_workers_pointing_at_own_listener() {
        let (mut lb, _, _) = balancer_with_foreign_workers();
        for kind in [WorkerKind::Managed { owner: ME }, WorkerKind::External] {
            let result = lb.execute(Command::AddWorker {
                name: "loop".into(),
                num_threads: 1,
                kind,
                host: HOST,
                port: Some(1337),
            });
            assert!(result.is_err());
        }
        assert_eq!(lb.workers.len(), 2);
    }

    #[tokio::test]
    async fn shutdown_keeps_foreign_workers_registered() {
        let (lb, _, _) = balancer_with_foreign_workers();
        let lb = RwLock::new(lb);

        shutdown(&lb).await.unwrap();

        assert_eq!(lb.read().unwrap().state().active_workers().count(), 2);
    }
}
