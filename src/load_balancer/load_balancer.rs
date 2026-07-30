use crate::config::{FIRST_WORKER_PORT, MAX_WORKERS_COUNT};
use crate::load_balancer::strategy::{
    LoadBalancingPolicy, LoadBalancingStrategy, StrategyRegistry,
};
use crate::load_balancer::worker::Worker;
use axum::http::{Request, Uri};
use color_eyre::eyre::eyre;
use hyper::body::Incoming;
use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub struct LoadBalancer {
    pub workers: Vec<Arc<Worker>>,
    pub strategy: Box<dyn LoadBalancingStrategy>,
    /// When `true`, the decision engine is allowed to switch strategies.
    /// A manual selection (TUI or `POST /strategy`) turns it off.
    pub auto_strategy: bool,
    strategy_registry: StrategyRegistry,
    ports_pool: VecDeque<u16>,
}

impl LoadBalancer {
    pub fn new(strategy_policy: LoadBalancingPolicy) -> color_eyre::Result<Self> {
        let strategy_registry = StrategyRegistry::default();

        let strategy = strategy_registry
            .build(&strategy_policy)
            .ok_or_else(|| eyre!("Failed to initialize load balancing strategy!"))?;

        Ok(LoadBalancer {
            workers: vec![],
            strategy,
            auto_strategy: true,
            strategy_registry,
            ports_pool: (FIRST_WORKER_PORT..FIRST_WORKER_PORT + MAX_WORKERS_COUNT).collect(),
        })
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

    pub fn spawn_worker(
        &mut self,
        num_threads: u8,
        name: String,
        port: Option<u16>,
    ) -> color_eyre::Result<()> {
        let port = port
            .or_else(|| self.ports_pool.pop_front())
            .ok_or_else(|| eyre!("No available ports to spawn new worker"))?;

        match Worker::new(name, port, num_threads) {
            Ok(worker) => {
                self.workers.push(Arc::new(worker));
                Ok(())
            }
            Err(e) => {
                self.ports_pool.push_front(port);
                Err(e)
            }
        }
    }

    pub fn close_worker(&mut self, worker_index: usize) {
        if worker_index < self.workers.len() {
            let worker = self.workers[worker_index].clone();
            let _ = worker.close();
        }
    }

    pub fn close_all_workers(&self) -> color_eyre::Result<()> {
        for worker in &self.workers {
            worker.close()?;
        }
        Ok(())
    }

    pub fn health_check(&self) {
        for worker in &self.workers {
            worker.health_check();
        }
    }

    /// Manual strategy selection. Disables automatic strategy switching.
    pub fn set_strategy(&mut self, strategy: LoadBalancingPolicy) -> color_eyre::Result<()> {
        self.apply_strategy(strategy)?;
        self.auto_strategy = false;
        Ok(())
    }

    pub fn enable_auto_strategy(&mut self) {
        self.auto_strategy = true;
    }

    pub fn set_auto_strategy(&mut self, strategy: LoadBalancingPolicy) -> color_eyre::Result<()> {
        if !self.auto_strategy {
            return Ok(());
        }
        self.apply_strategy(strategy)
    }

    fn apply_strategy(&mut self, strategy: LoadBalancingPolicy) -> color_eyre::Result<()> {
        // Don't rebuild an identical strategy (would reset e.g. Round Robin state).
        if self.strategy.policy() == strategy {
            return Ok(());
        }

        self.strategy = self
            .strategy_registry
            .build(&strategy)
            .ok_or(eyre!("Failed to set strategy!"))?;
        Ok(())
    }

    pub fn take_closed_workers(&mut self) -> Vec<Arc<Worker>> {
        self.workers
            .extract_if(.., |worker| {
                !worker.is_running() && Arc::strong_count(worker) == 1
            })
            .collect()
    }

    pub fn release_port(&mut self, port: u16) {
        self.ports_pool.push_back(port);
    }
}

fn lock_err<E: std::fmt::Display>(e: E) -> color_eyre::Report {
    eyre!("load balancer lock poisoned: {e}")
}

pub async fn prune_workers(load_balancer: &RwLock<LoadBalancer>) -> color_eyre::Result<()> {
    let closed_workers = load_balancer.write().map_err(lock_err)?.take_closed_workers();

    for worker in closed_workers {
        if let Err(e) = worker.shutdown().await {
            log::error!("Failed to shut down {}: {}", worker.name, e);
        }
        load_balancer.write().map_err(lock_err)?.release_port(worker.port);
    }

    Ok(())
}

pub async fn shutdown(load_balancer: &RwLock<LoadBalancer>) -> color_eyre::Result<()> {
    load_balancer.read().map_err(lock_err)?.close_all_workers()?;

    loop {
        prune_workers(load_balancer).await?;

        if load_balancer.read().map_err(lock_err)?.workers.is_empty() {
            return Ok(());
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
