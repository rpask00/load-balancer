use crate::config::{FIRST_WORKER_PORT, MAX_WORKERS_COUNT, PORT};
use crate::load_balancer::strategy::LoadBalancingPolicy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

pub type WorkerId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerLifecycle {
    Active,
    Draining,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSpec {
    pub name: String,
    pub port: u16,
    pub num_threads: u8,
    pub lifecycle: WorkerLifecycle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LbState {
    pub policy: LoadBalancingPolicy,
    pub auto_strategy: bool,
    pub workers: BTreeMap<WorkerId, WorkerSpec>,
    next_worker_id: WorkerId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    SetStrategy(LoadBalancingPolicy),
    AutoStrategy(LoadBalancingPolicy),
    EnableAutoStrategy,
    AddWorker {
        name: String,
        num_threads: u8,
        port: Option<u16>,
    },
    CloseWorker(WorkerId),
    RemoveWorker(WorkerId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandResponse {
    Done,
    WorkerAdded { id: WorkerId, port: u16 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandError {
    NoFreePort,
    PortInUse(u16),
    InvalidPort(u16),
    InvalidThreadCount(u8),
    UnknownWorker(WorkerId),
    WorkerNotDraining(WorkerId),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::NoFreePort => write!(f, "no free worker ports left"),
            CommandError::PortInUse(port) => write!(f, "port {port} is already in use"),
            CommandError::InvalidPort(port) => write!(f, "port {port} cannot be used"),
            CommandError::InvalidThreadCount(n) => write!(f, "invalid thread count: {n}"),
            CommandError::UnknownWorker(id) => write!(f, "unknown worker {id}"),
            CommandError::WorkerNotDraining(id) => {
                write!(f, "worker {id} must be closed before it can be removed")
            }
        }
    }
}

impl std::error::Error for CommandError {}

impl LbState {
    pub fn new(policy: LoadBalancingPolicy) -> Self {
        Self {
            policy,
            auto_strategy: true,
            workers: BTreeMap::new(),
            next_worker_id: 1,
        }
    }

    pub fn active_workers(&self) -> impl Iterator<Item = (&WorkerId, &WorkerSpec)> {
        self.workers
            .iter()
            .filter(|(_, spec)| spec.lifecycle == WorkerLifecycle::Active)
    }

    pub fn apply(&mut self, command: Command) -> Result<CommandResponse, CommandError> {
        match command {
            Command::SetStrategy(policy) => {
                self.policy = policy;
                self.auto_strategy = false;
            }
            Command::AutoStrategy(policy) => {
                if self.auto_strategy {
                    self.policy = policy;
                }
            }
            Command::EnableAutoStrategy => self.auto_strategy = true,
            Command::AddWorker {
                name,
                num_threads,
                port,
            } => return self.add_worker(name, num_threads, port),
            Command::CloseWorker(id) => {
                let spec = self
                    .workers
                    .get_mut(&id)
                    .ok_or(CommandError::UnknownWorker(id))?;
                spec.lifecycle = WorkerLifecycle::Draining;
            }
            Command::RemoveWorker(id) => {
                let spec = self.workers.get(&id).ok_or(CommandError::UnknownWorker(id))?;
                if spec.lifecycle != WorkerLifecycle::Draining {
                    return Err(CommandError::WorkerNotDraining(id));
                }
                self.workers.remove(&id);
            }
        }

        Ok(CommandResponse::Done)
    }

    fn add_worker(
        &mut self,
        name: String,
        num_threads: u8,
        port: Option<u16>,
    ) -> Result<CommandResponse, CommandError> {
        if num_threads == 0 {
            return Err(CommandError::InvalidThreadCount(num_threads));
        }

        let port = match port {
            Some(port) if port == 0 || port == PORT => return Err(CommandError::InvalidPort(port)),
            Some(port) if self.port_in_use(port) => return Err(CommandError::PortInUse(port)),
            Some(port) => port,
            None => self.lowest_free_port().ok_or(CommandError::NoFreePort)?,
        };

        let id = self.next_worker_id;
        self.next_worker_id += 1;
        self.workers.insert(
            id,
            WorkerSpec {
                name,
                port,
                num_threads,
                lifecycle: WorkerLifecycle::Active,
            },
        );

        Ok(CommandResponse::WorkerAdded { id, port })
    }

    fn port_in_use(&self, port: u16) -> bool {
        self.workers.values().any(|spec| spec.port == port)
    }

    fn lowest_free_port(&self) -> Option<u16> {
        (FIRST_WORKER_PORT..FIRST_WORKER_PORT.saturating_add(MAX_WORKERS_COUNT))
            .find(|&port| !self.port_in_use(port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(state: &mut LbState, port: Option<u16>) -> Result<CommandResponse, CommandError> {
        state.apply(Command::AddWorker {
            name: "w".into(),
            num_threads: 4,
            port,
        })
    }

    #[test]
    fn same_commands_give_same_state() {
        let commands = vec![
            Command::AddWorker { name: "a".into(), num_threads: 2, port: None },
            Command::AddWorker { name: "b".into(), num_threads: 3, port: Some(5000) },
            Command::SetStrategy(LoadBalancingPolicy::LeastLoad),
            Command::CloseWorker(1),
            Command::RemoveWorker(1),
            Command::AddWorker { name: "c".into(), num_threads: 1, port: None },
        ];

        let mut a = LbState::new(LoadBalancingPolicy::RoundRobin);
        let mut b = LbState::new(LoadBalancingPolicy::RoundRobin);
        for command in commands {
            assert_eq!(a.apply(command.clone()), b.apply(command));
        }
        assert_eq!(a, b);
    }

    #[test]
    fn assigns_lowest_free_port_and_reuses_freed_ports() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);
        assert_eq!(add(&mut state, None), Ok(CommandResponse::WorkerAdded { id: 1, port: FIRST_WORKER_PORT }));
        assert_eq!(add(&mut state, None), Ok(CommandResponse::WorkerAdded { id: 2, port: FIRST_WORKER_PORT + 1 }));

        state.apply(Command::CloseWorker(1)).unwrap();
        state.apply(Command::RemoveWorker(1)).unwrap();

        // Port is reused, id is not.
        assert_eq!(add(&mut state, None), Ok(CommandResponse::WorkerAdded { id: 3, port: FIRST_WORKER_PORT }));
    }

    #[test]
    fn rejects_bad_ports_and_thread_counts() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);
        add(&mut state, Some(4000)).unwrap();

        assert_eq!(add(&mut state, Some(4000)), Err(CommandError::PortInUse(4000)));
        assert_eq!(add(&mut state, Some(0)), Err(CommandError::InvalidPort(0)));
        assert_eq!(add(&mut state, Some(PORT)), Err(CommandError::InvalidPort(PORT)));
        assert_eq!(
            state.apply(Command::AddWorker { name: "w".into(), num_threads: 0, port: None }),
            Err(CommandError::InvalidThreadCount(0))
        );
        assert_eq!(state.workers.len(), 1);
    }

    #[test]
    fn remove_requires_draining() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);
        add(&mut state, None).unwrap();

        assert_eq!(state.apply(Command::RemoveWorker(1)), Err(CommandError::WorkerNotDraining(1)));
        assert_eq!(state.apply(Command::RemoveWorker(9)), Err(CommandError::UnknownWorker(9)));

        state.apply(Command::CloseWorker(1)).unwrap();
        state.apply(Command::CloseWorker(1)).unwrap(); // idempotent
        assert_eq!(state.apply(Command::RemoveWorker(1)), Ok(CommandResponse::Done));
        assert!(state.workers.is_empty());
    }

    #[test]
    fn auto_strategy_respects_manual_choice() {
        let mut state = LbState::new(LoadBalancingPolicy::RoundRobin);

        state.apply(Command::AutoStrategy(LoadBalancingPolicy::LeastLoad)).unwrap();
        assert_eq!(state.policy, LoadBalancingPolicy::LeastLoad);

        state.apply(Command::SetStrategy(LoadBalancingPolicy::LeastConnections)).unwrap();
        state.apply(Command::AutoStrategy(LoadBalancingPolicy::RoundRobin)).unwrap();
        assert_eq!(state.policy, LoadBalancingPolicy::LeastConnections);
        assert!(!state.auto_strategy);

        state.apply(Command::EnableAutoStrategy).unwrap();
        state.apply(Command::AutoStrategy(LoadBalancingPolicy::RoundRobin)).unwrap();
        assert_eq!(state.policy, LoadBalancingPolicy::RoundRobin);
    }
}
