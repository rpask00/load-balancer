use crate::load_balancer::state::{
    Command, CommandResponse, LbState, WorkerId, WorkerLifecycle,
};
use crate::load_balancer::strategy::{
    LoadBalancingPolicy, LoadBalancingStrategy, StrategyRegistry,
};
use crate::load_balancer::worker::{Worker, WorkerStatus};
use axum::http::{Request, Uri};
use color_eyre::eyre::eyre;
use hyper::body::Incoming;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub struct LoadBalancer {
    state: LbState,
    pub workers: Vec<Arc<Worker>>,
    pub strategy: Box<dyn LoadBalancingStrategy>,
    strategy_registry: StrategyRegistry,
    retiring: Vec<Arc<Worker>>,
}

impl LoadBalancer {
    pub fn new(policy: LoadBalancingPolicy) -> color_eyre::Result<Self> {
        let strategy_registry = StrategyRegistry::default();

        let strategy = strategy_registry
            .build(&policy)
            .ok_or_else(|| eyre!("Failed to initialize load balancing strategy!"))?;

        Ok(LoadBalancer {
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

    pub fn execute(&mut self, command: Command) -> color_eyre::Result<CommandResponse> {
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
                None => match Worker::new(id, spec.name.clone(), spec.port, spec.num_threads) {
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
            if worker.status() != WorkerStatus::Closed {
                let _ = worker.close();
                self.retiring.push(worker);
            }
        }

        failures
    }

    pub fn prepare_request(
        &self,
        mut worker_uri: String,
        req: Request<Incoming>,
    ) -> color_eyre::Result<Request<Incoming>> {
        if let Some(path_and_query) = req.uri().path_and_query() {
            worker_uri.push_str(path_and_query.as_str());
        }

        let new_uri = Uri::from_str(&worker_uri)?;

        let headers = req.headers().clone();

        let mut new_req = Request::builder()
            .method(req.method())
            .uri(new_uri)
            .body(req.into_body())?;

        for (key, value) in headers.iter() {
            new_req.headers_mut().insert(key, value.clone());
        }

        Ok(new_req)
    }

    pub fn health_check(&self) {
        for worker in &self.workers {
            worker.health_check();
        }
    }

    fn take_finished_workers(&mut self) -> Vec<Arc<Worker>> {
        let dead: Vec<WorkerId> = self
            .workers
            .iter()
            .filter(|w| w.status() == WorkerStatus::NotResponding)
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
                    self.state
                        .workers
                        .get(&w.id)
                        .is_some_and(|spec| spec.lifecycle == WorkerLifecycle::Draining)
                })
                .cloned(),
        );

        finished
    }

    fn is_empty(&self) -> bool {
        self.state.workers.is_empty() && self.retiring.is_empty()
    }
}

fn lock_err<E: std::fmt::Display>(e: E) -> color_eyre::Report {
    eyre!("load balancer lock poisoned: {e}")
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

pub async fn shutdown(load_balancer: &RwLock<LoadBalancer>) -> color_eyre::Result<()> {
    {
        let mut load_balancer = load_balancer.write().map_err(lock_err)?;
        let active: Vec<WorkerId> = load_balancer
            .state()
            .active_workers()
            .map(|(&id, _)| id)
            .collect();
        for id in active {
            load_balancer.execute(Command::CloseWorker(id))?;
        }
    }

    loop {
        prune_workers(load_balancer).await?;

        if load_balancer.read().map_err(lock_err)?.is_empty() {
            return Ok(());
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
